//! An async JSON-RPC client over a language server's stdio — the "actor".
//!
//! [`transport`](super::transport) gave us *one JSON value in, one JSON value
//! out*. That is not enough to drive a real conversation, because a language
//! server does not answer in lock-step:
//!
//! - Responses can arrive **out of order** (we send request 1 then 2; the server
//!   may answer 2 first).
//! - **Notifications** (`$/progress`, log messages) and even server-initiated
//!   **requests** (`window/workDoneProgress/create`) are interleaved with the
//!   responses we're waiting for.
//!
//! So we cannot just "write a request, then read the next frame and call it the
//! answer" — the next frame might be a progress notification for something else.
//!
//! ## The actor pattern
//!
//! The rule that makes this tractable: **exactly one task owns the read side of
//! the stream.** Two tasks calling `read_message` on the same stdout would race
//! and tear each other's frames in half. So we spawn a single background *reader
//! task* that owns stdout forever, and everyone else communicates with it through
//! channels:
//!
//! ```text
//!   caller ──request()──►  writes to stdin ─────────────────► server
//!                          registers a oneshot in `pending`
//!
//!   server ──frame────►  reader task  ──is it a response?──► deliver via the
//!                        (owns stdout)   match on `id`        matching oneshot
//!                                      ──a notification?────► push onto `mpsc`
//! ```
//!
//! Two channel types do the routing, and the choice is not arbitrary:
//! - [`oneshot`] — a channel that carries **exactly one** value, once. That is the
//!   precise shape of a request/response: one question, one answer. We make a
//!   fresh `oneshot` per request and stash the sender in a map keyed by request id.
//! - [`mpsc`] — a **stream** of many values over time. That is the shape of
//!   notifications: an open-ended sequence the reader keeps pushing onto.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::lsp::transport::{read_message, write_message};

/// The map from a request id to the `oneshot` that is waiting for its response.
///
/// - `Arc` — the map is *shared* between the reader task and every caller of
///   [`Client::request`]. `Arc` is the "many owners of one heap value" pointer;
///   without it we couldn't hand a handle to the spawned task *and* keep one.
/// - `std::sync::Mutex` (not `tokio`'s) — the critical section is a single
///   `HashMap` insert or remove: microseconds, and crucially it **never spans an
///   `.await`**. For that, the plain std mutex is the right tool and it's faster.
///   (Rule of thumb: reach for `tokio::sync::Mutex` *only* when you must hold the
///   lock across an `.await` — see [`Client::stdin`] below for the contrast.)
type Pending = Arc<StdMutex<HashMap<i64, oneshot::Sender<Value>>>>;

/// A live connection to a language server.
///
/// Construct one with [`Client::spawn`]. Then issue [`request`](Client::request)s
/// and [`notify`](Client::notify)cations, and drain server-sent messages with
/// [`next_notification`](Client::next_notification).
pub struct Client {
    /// The server's stdin — what *we* write requests to.
    ///
    /// Behind a `tokio::sync::Mutex` because [`write_message`] is `async`: we hold
    /// the lock *across* the `.await` on the write, so callers can't interleave
    /// half a frame with each other. Holding a lock across `.await` is exactly the
    /// case a std mutex forbids and the tokio mutex exists for. The mutex is also
    /// what lets `request`/`notify` take `&self` (shared) rather than `&mut self` —
    /// so later a single `Client` can be shared by many concurrent callers.
    stdin: Mutex<ChildStdin>,

    /// Requests awaiting their responses, keyed by id. Shared with the reader task.
    pending: Pending,

    /// The next request id to hand out. An atomic counter instead of a lock: `id`
    /// generation is a single increment, and `fetch_add` does it without anyone
    /// ever blocking.
    next_id: AtomicI64,

    /// The receiving end of the notification stream, in an `Option` so it can be
    /// handed off to a background drainer (see [`drain_notifications`]). Reading it
    /// needs `&mut self` (an `mpsc` receiver is single-consumer), which is why
    /// [`next_notification`](Client::next_notification) takes `&mut self`.
    ///
    /// [`drain_notifications`]: Client::drain_notifications
    notifications: Option<mpsc::UnboundedReceiver<Value>>,

    /// The child process handle, kept so we can [`kill`](Client::kill) it. We also
    /// set `kill_on_drop`, so a dropped `Client` doesn't leak a rust-analyzer.
    child: Child,

    /// The spawned reader task. We keep its handle so the task lives as long as the
    /// `Client`; we never `.await` it — it ends on its own at EOF (see `reader_loop`).
    _reader: JoinHandle<()>,
}

impl Client {
    /// Spawn `command` as a language server and start the reader task.
    ///
    /// `command` is a not-yet-spawned [`tokio::process::Command`] (e.g.
    /// `Command::new("rust-analyzer")`). We force its stdio wiring ourselves so the
    /// caller can't get it wrong: piped stdin/stdout (the protocol channel) and
    /// inherited stderr (the server's own logs flow to our terminal).
    pub fn spawn(mut command: Command) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .context("failed to spawn language server — is it installed and on PATH?")?;

        // Take the pipe handles out of the child so we own them outright.
        let stdin = child.stdin.take().context("child process had no stdin")?;
        let stdout = child.stdout.take().context("child process had no stdout")?;

        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));

        // The notification stream: the reader task holds the `Sender`, we keep the
        // `Receiver`. "Unbounded" = the reader never blocks trying to hand us a
        // notification (a bounded channel could stall the reader if we're slow to
        // drain, which would also stall responses — not what we want).
        let (notif_tx, notif_rx) = mpsc::unbounded_channel();

        // Spawn the one task that owns stdout. `tokio::spawn` schedules this future
        // to run concurrently on the runtime; it needs everything it captures to be
        // `'static` + `Send`, which is why we hand it *owned* clones (the `Arc`, the
        // `Sender`) rather than borrows.
        let reader = tokio::spawn(reader_loop(
            BufReader::new(stdout),
            pending.clone(),
            notif_tx,
        ));

        Ok(Self {
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicI64::new(1),
            notifications: Some(notif_rx),
            child,
            _reader: reader,
        })
    }

    /// Send a request and await its response.
    ///
    /// This is where correlation happens: we allocate an id, register a `oneshot`
    /// under it, send the framed request, and then `.await` the `oneshot`. Our task
    /// suspends there — doing nothing, occupying no thread — until the reader task
    /// matches a response to our id and fires the sender. The runtime wakes us with
    /// the answer.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();

        // Register BEFORE we send. If we sent first, a very fast server could have
        // its response read by the reader task before our entry exists in the map —
        // and the reader would drop it as "unmatched". Insert first closes that gap.
        self.pending.lock().unwrap().insert(id, tx);

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        // Scope the stdin lock tightly: acquire, write one frame, release. We do NOT
        // hold it across the response `.await` below — that would serialize the whole
        // conversation to one outstanding request at a time.
        {
            let mut stdin = self.stdin.lock().await;
            write_message(&mut *stdin, &request)
                .await
                .context("failed to send request to language server")?;
        }

        // Suspend until the reader delivers our response. An `Err` here means the
        // sender was dropped without sending — i.e. the reader task ended (server
        // closed the stream) before we got an answer.
        let response = rx
            .await
            .context("language server connection closed before it responded")?;

        // A JSON-RPC response has either `result` or `error`. Surface errors.
        if let Some(error) = response.get("error") {
            anyhow::bail!("language server returned an error: {error}");
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send a notification: a message with a `method` but **no `id`**, because no
    /// response is expected (e.g. `initialized`, `textDocument/didOpen`).
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut stdin = self.stdin.lock().await;
        write_message(&mut *stdin, &notification)
            .await
            .context("failed to send notification to language server")?;
        Ok(())
    }

    /// Reply to a *server-initiated* request. Some LSP flows have the server ask us
    /// something (e.g. `window/workDoneProgress/create`); it waits for a response
    /// carrying the same `id`. We echo that id back verbatim, hence `Value`.
    pub async fn respond(&self, id: Value, result: Value) -> Result<()> {
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        let mut stdin = self.stdin.lock().await;
        write_message(&mut *stdin, &response)
            .await
            .context("failed to send response to language server")?;
        Ok(())
    }

    /// Await the next server-sent notification (or server-initiated request).
    ///
    /// Returns `None` when the stream is exhausted — the reader task has ended and
    /// no more messages will ever come. This is what [`lifecycle`](super) will loop
    /// on, watching for the `$/progress` that says "indexing done".
    pub async fn next_notification(&mut self) -> Option<Value> {
        match self.notifications.as_mut() {
            Some(receiver) => receiver.recv().await,
            None => None,
        }
    }

    /// Hand the notification stream to a background task that drains and discards it.
    ///
    /// During startup we read notifications to detect readiness. Afterwards nobody
    /// consumes them — yet the server keeps sending diagnostics and progress, and the
    /// unbounded channel would otherwise grow without bound over a long-lived session.
    /// This spawns a task that discards them, keeping a shared, long-lived client
    /// bounded. After calling it, [`next_notification`](Client::next_notification)
    /// returns `None`. (A future diagnostics tool would *route* these instead of
    /// discarding them.)
    pub fn drain_notifications(&mut self) {
        if let Some(mut receiver) = self.notifications.take() {
            tokio::spawn(async move { while receiver.recv().await.is_some() {} });
        }
    }

    /// Terminate the language server process.
    pub async fn kill(&mut self) -> Result<()> {
        self.child
            .kill()
            .await
            .context("failed to stop language server")?;
        Ok(())
    }
}

/// The one task that owns stdout. It reads frames forever and routes each one:
/// responses go back to the waiting `oneshot`; everything else is pushed onto the
/// notification `mpsc`. It ends (returns) on clean EOF, a read error, or when the
/// `Client` — and thus the notification receiver — has been dropped.
async fn reader_loop(
    mut reader: BufReader<ChildStdout>,
    pending: Pending,
    notifications: mpsc::UnboundedSender<Value>,
) {
    loop {
        match read_message(&mut reader).await {
            Ok(Some(message)) => {
                // A *response* carries an `id` and has no `method`. A *notification*
                // has a `method` and no `id`. A *server request* has both — we treat
                // it like a notification (surface it; `respond` handles the reply).
                let is_response = message.get("id").is_some() && message.get("method").is_none();

                if is_response {
                    let id = message.get("id").and_then(Value::as_i64);
                    if let Some(id) = id {
                        // Take the waiting sender out of the map and fire it. If the
                        // receiver was already dropped (caller gave up), `send` errors
                        // and we simply discard — nothing to deliver to.
                        if let Some(tx) = pending.lock().unwrap().remove(&id) {
                            let _ = tx.send(message);
                            continue;
                        }
                    }
                    tracing::warn!(%message, "response with no matching pending request");
                } else if notifications.send(message).is_err() {
                    // The receiver is gone — the `Client` was dropped. No one is
                    // listening and no one ever will be again, so stop reading.
                    break;
                }
            }
            Ok(None) => {
                // Clean EOF at a frame boundary: the server closed its output.
                tracing::info!("language server closed its output stream");
                break;
            }
            Err(error) => {
                tracing::error!(%error, "error reading from language server");
                break;
            }
        }
    }
}
