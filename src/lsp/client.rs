//! An async JSON-RPC client for a language server, normally over its stdio.
//!
//! A language server does not answer in lock-step. Responses can arrive out of
//! order, and notifications and server-initiated requests are interleaved with
//! them, so "write a request, read the next frame" is wrong.
//!
//! Instead one background task owns the read side and routes every frame. A
//! response goes to the `oneshot` registered under its id. Everything else goes
//! onto an `mpsc` stream. Only one task may read: two readers on the same stdout
//! would tear each other's frames apart.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::lsp::transport::{read_message, write_message};

/// Shared with the reader task. A std mutex is enough because the lock is never
/// held across an `.await`.
type Pending = Arc<StdMutex<PendingState>>;

/// `closed` sits under the same lock as the map on purpose. Checking that the
/// connection is up and registering a waiter are then one step, so a request can
/// never park a waiter in a map that nobody will read again.
#[derive(Default)]
struct PendingState {
    /// Set by the reader task on its way out. No response can arrive after this.
    closed: bool,
    /// Requests awaiting a response, keyed by id.
    waiters: HashMap<i64, oneshot::Sender<Value>>,
}

/// Every critical section is a single map operation, so the state is still
/// consistent if a holder panicked. Recovering from poison keeps one panic from
/// turning into a panic in every later request.
fn lock(pending: &StdMutex<PendingState>) -> MutexGuard<'_, PendingState> {
    pending.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Fails every waiting request when the reader task ends, however it ends. A
/// dropped sender wakes its caller with an error. As a drop guard it also runs if
/// the reader panics, where code after the loop would not.
struct CloseOnExit(Pending);

impl Drop for CloseOnExit {
    fn drop(&mut self) {
        let mut pending = lock(&self.0);
        pending.closed = true;
        pending.waiters.clear();
    }
}

/// Long enough for a cold query on a large workspace, short enough that a stuck
/// server surfaces as an error while the agent is still waiting on the tool call.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// JSON-RPC error code for a method the receiver does not implement.
const METHOD_NOT_FOUND: i64 = -32601;

/// Boxed so the same `Client` runs over a child's stdin or an in-memory pipe.
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// A live connection to a language server.
pub struct Client {
    /// A tokio mutex, because the lock is held across the write's `.await` so two
    /// callers cannot interleave halves of a frame. It is also what lets `request`
    /// take `&self`, so one `Client` can serve many concurrent callers.
    ///
    /// In an `Arc` because the background task that answers server requests after
    /// startup writes too.
    writer: Arc<Mutex<Writer>>,

    pending: Pending,

    next_id: AtomicI64,

    request_timeout: Duration,

    /// An `Option` so the stream can be handed to a background drainer.
    notifications: Option<mpsc::UnboundedReceiver<Value>>,

    /// `None` when the connection was built from plain streams.
    ///
    /// Behind a mutex so the process can be stopped through `&self`, which is all
    /// a shared client has.
    child: Mutex<Option<Child>>,

    /// Held so the task lives as long as the `Client`. It ends on its own at EOF.
    _reader: JoinHandle<()>,

    /// The reader task holds the sending half and never sends. The channel
    /// closing is the signal: it means the reader task has ended.
    reader_alive: watch::Receiver<()>,
}

impl Client {
    /// Spawn `command` as a language server and start the reader task.
    ///
    /// The stdio wiring is forced here so callers cannot get it wrong: stdin and
    /// stdout are the protocol channel, stderr is inherited.
    pub fn spawn(mut command: Command) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .context("failed to start the language server (is it installed and on PATH?)")?;

        let stdin = child.stdin.take().context("child process had no stdin")?;
        let stdout = child.stdout.take().context("child process had no stdout")?;

        Ok(Self::start(stdout, stdin, Some(child)))
    }

    /// Run the client over an existing pair of streams instead of a child process.
    ///
    /// This is what lets the tests script a fake server over an in-memory pipe.
    pub fn from_streams<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::start(reader, writer, None)
    }

    fn start<R, W>(reader: R, writer: W, child: Option<Child>) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let pending: Pending = Arc::new(StdMutex::new(PendingState::default()));

        // Unbounded, so a slow consumer can never stall the reader. A stalled
        // reader would also stall every response.
        let (notif_tx, notif_rx) = mpsc::unbounded_channel();
        let (alive_tx, reader_alive) = watch::channel(());

        let reader = tokio::spawn(reader_loop(
            BufReader::new(reader),
            pending.clone(),
            notif_tx,
            alive_tx,
        ));

        Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
            pending,
            next_id: AtomicI64::new(1),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            notifications: Some(notif_rx),
            child: Mutex::new(child),
            _reader: reader,
            reader_alive,
        }
    }

    /// Resolves once the connection is gone: the server exited, closed its output,
    /// or sent something unreadable. Requests made after this fail at once.
    pub async fn closed(&self) {
        let mut reader_alive = self.reader_alive.clone();
        while reader_alive.changed().await.is_ok() {}
    }

    /// Change how long [`request`](Client::request) waits for a response.
    pub fn set_request_timeout(&mut self, request_timeout: Duration) {
        self.request_timeout = request_timeout;
    }

    /// Send a request and await its response.
    ///
    /// Fails if the server returns an error, goes away, or does not answer within
    /// the request timeout.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();

        // Register before sending. Otherwise a fast server could answer before the
        // entry exists and the reader would drop the response as unmatched.
        {
            let mut pending = lock(&self.pending);
            if pending.closed {
                anyhow::bail!("language server connection is closed, cannot send {method}");
            }
            pending.waiters.insert(id, tx);
        }

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        // The lock covers one frame only. Holding it until the response arrived
        // would limit the whole connection to one outstanding request.
        {
            let mut writer = self.writer.lock().await;
            let sent = write_message(&mut *writer, &request).await;
            if sent.is_err() {
                // The request never left, so no response will come for this id.
                lock(&self.pending).waiters.remove(&id);
            }
            sent.with_context(|| format!("failed to send {method} to language server"))?;
        }

        let response = match timeout(self.request_timeout, rx).await {
            Ok(Ok(response)) => response,
            Ok(Err(_reader_ended)) => {
                anyhow::bail!("language server connection closed before it responded to {method}")
            }
            Err(_elapsed) => {
                lock(&self.pending).waiters.remove(&id);
                // Best effort: the server may be too stuck to read this, and the
                // timeout is the error the caller needs either way.
                let _ = self.notify("$/cancelRequest", json!({ "id": id })).await;
                anyhow::bail!(
                    "language server did not answer {method} within {:?}",
                    self.request_timeout
                )
            }
        };

        if let Some(error) = response.get("error") {
            anyhow::bail!("language server returned an error: {error}");
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Send a notification: a message with no `id`, so no response is expected.
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut writer = self.writer.lock().await;
        write_message(&mut *writer, &notification)
            .await
            .context("failed to send notification to language server")?;
        Ok(())
    }

    /// Reply to `message` if it is a server-initiated request. Notifications need
    /// no reply and are left alone.
    pub async fn answer_server_request(&self, message: &Value) -> Result<()> {
        answer_server_request(&self.writer, message).await
    }

    /// Await the next server-sent notification or server-initiated request.
    ///
    /// Returns `None` once the reader task has ended, or after
    /// [`handle_messages_in_background`](Client::handle_messages_in_background).
    pub async fn next_notification(&mut self) -> Option<Value> {
        match self.notifications.as_mut() {
            Some(receiver) => receiver.recv().await,
            None => None,
        }
    }

    /// Hand the notification stream to a background task for the rest of the
    /// session. The task answers server requests and discards notifications.
    ///
    /// Nobody reads the stream after startup, but the server keeps using it. Left
    /// alone, the unbounded channel would grow for the life of the session, and
    /// every server request (rust-analyzer sends one before each progress report)
    /// would wait for a reply that never comes.
    pub fn handle_messages_in_background(&mut self) {
        if let Some(mut receiver) = self.notifications.take() {
            let writer = self.writer.clone();
            tokio::spawn(async move {
                while let Some(message) = receiver.recv().await {
                    if let Err(error) = answer_server_request(&writer, &message).await {
                        // A failed write means the server is gone. Dropping the
                        // receiver lets the reader task wind down as well.
                        tracing::warn!(%error, "stopped answering language server requests");
                        break;
                    }
                }
            });
        }
    }

    /// Stop the server the way LSP prescribes: a `shutdown` request, then an
    /// `exit` notification, after which the server ends its own process. That
    /// gives it the chance to finish what it is doing and flush what it caches.
    ///
    /// If it has not gone within `grace` it is killed, and the error says so.
    pub async fn shutdown(&self, grace: Duration) -> Result<()> {
        let polite = async {
            self.request("shutdown", Value::Null).await?;
            self.notify("exit", Value::Null).await?;
            self.closed().await;
            anyhow::Ok(())
        };
        let outcome = match timeout(grace, polite).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.context("language server did not shut down cleanly")),
            Err(_elapsed) => Err(anyhow::anyhow!(
                "language server did not shut down within {grace:?}"
            )),
        };

        if let Some(child) = self.child.lock().await.as_mut() {
            // A server that closed its output has normally exited. Reap it, and
            // kill it if it is somehow still running.
            let exited = outcome.is_ok() && timeout(grace, child.wait()).await.is_ok();
            if !exited {
                child
                    .kill()
                    .await
                    .context("failed to kill the language server")?;
            }
        }
        outcome
    }

    /// Kill the language server process at once, if this client spawned one.
    pub async fn kill(&self) -> Result<()> {
        if let Some(child) = self.child.lock().await.as_mut() {
            child
                .kill()
                .await
                .context("failed to stop language server")?;
        }
        Ok(())
    }
}

async fn answer_server_request(writer: &Mutex<Writer>, message: &Value) -> Result<()> {
    let Some(reply) = reply_to_server_request(message) else {
        return Ok(());
    };
    let mut writer = writer.lock().await;
    write_message(&mut *writer, &reply)
        .await
        .context("failed to answer a language server request")?;
    Ok(())
}

/// The reply owed to a server-initiated request, or `None` if `message` is not a
/// request.
///
/// A request the server never hears back on can stall it, so every request gets
/// an answer: an acknowledgement where that is all the server needs, and a
/// "method not found" error for anything this client does not implement.
fn reply_to_server_request(message: &Value) -> Option<Value> {
    let id = message.get("id")?;
    let method = message.get("method")?.as_str()?;

    let outcome = match method {
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability" => Ok(Value::Null),
        refresh if refresh.starts_with("workspace/") && refresh.ends_with("/refresh") => {
            Ok(Value::Null)
        }
        // One entry per requested item. `null` tells the server to use its default.
        "workspace/configuration" => {
            let items = message["params"]["items"].as_array().map_or(0, Vec::len);
            Ok(Value::Array(vec![Value::Null; items]))
        }
        other => Err(json!({
            "code": METHOD_NOT_FOUND,
            "message": format!("groundwire does not handle {other}"),
        })),
    };

    Some(match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    })
}

/// The one task that owns the read side. It ends on EOF, on a read error, or once
/// the `Client` (and with it the notification receiver) has been dropped.
async fn reader_loop<R>(
    mut reader: BufReader<R>,
    pending: Pending,
    notifications: mpsc::UnboundedSender<Value>,
    // Dropped when this function returns or unwinds, after `_close` below, so
    // `Client::closed` resolves only once the pending map is marked closed.
    _alive: watch::Sender<()>,
) where
    R: AsyncRead + Unpin,
{
    let _close = CloseOnExit(pending.clone());

    loop {
        match read_message(&mut reader).await {
            Ok(Some(message)) => {
                // A response has an `id` and no `method`. A server request has
                // both, and is surfaced on the notification stream.
                let is_response = message.get("id").is_some() && message.get("method").is_none();

                if is_response {
                    let id = message.get("id").and_then(Value::as_i64);
                    if let Some(id) = id
                        && let Some(tx) = lock(&pending).waiters.remove(&id)
                    {
                        // A send error means the caller gave up waiting.
                        let _ = tx.send(message);
                        continue;
                    }
                    tracing::warn!(%message, "response with no matching pending request");
                } else if notifications.send(message).is_err() {
                    break;
                }
            }
            Ok(None) => {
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

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context as TaskContext, Poll};
    use std::time::Duration;

    use serde_json::json;
    use tokio::io::AsyncWrite;
    use tokio::time::timeout;

    use super::{Client, METHOD_NOT_FOUND, lock, reply_to_server_request};
    use crate::lsp::testing::connect;

    const LIMIT: Duration = Duration::from_secs(5);

    /// Bound a future so a routing bug fails the test instead of hanging it.
    async fn within<F: Future>(future: F) -> F::Output {
        timeout(LIMIT, future).await.expect("timed out")
    }

    #[tokio::test]
    async fn responses_are_matched_by_id_not_by_arrival_order() {
        let (client, mut server) = connect();
        let client = Arc::new(client);

        let first = tokio::spawn({
            let client = client.clone();
            async move { client.request("first", json!({})).await }
        });
        let second = tokio::spawn({
            let client = client.clone();
            async move { client.request("second", json!({})).await }
        });

        // Answer in the opposite order to arrival, echoing each method as its result.
        let earlier = within(server.recv()).await;
        let later = within(server.recv()).await;
        server.reply(&later, later["method"].clone()).await;
        server.reply(&earlier, earlier["method"].clone()).await;

        assert_eq!(within(first).await.unwrap().unwrap(), json!("first"));
        assert_eq!(within(second).await.unwrap().unwrap(), json!("second"));
    }

    #[tokio::test]
    async fn interleaved_server_messages_do_not_disturb_a_pending_request() {
        let (mut client, mut server) = connect();

        let script = async {
            let request = server.recv().await;
            server.notify("$/progress", json!({ "token": "t" })).await;
            server
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "window/workDoneProgress/create",
                    "params": { "token": "t" }
                }))
                .await;
            server.reply(&request, json!("answer")).await;
        };
        let (result, ()) =
            within(async { tokio::join!(client.request("query", json!({})), script) }).await;
        assert_eq!(result.unwrap(), json!("answer"));

        let notification = within(client.next_notification()).await.unwrap();
        assert_eq!(notification["method"], "$/progress");
        let server_request = within(client.next_notification()).await.unwrap();
        assert_eq!(server_request["method"], "window/workDoneProgress/create");
        assert_eq!(server_request["id"], 99);
    }

    #[tokio::test]
    async fn error_response_becomes_an_error() {
        let (client, mut server) = connect();

        let script = async {
            let request = server.recv().await;
            server
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": { "code": -32601, "message": "no such method" }
                }))
                .await;
        };
        let (result, ()) =
            within(async { tokio::join!(client.request("bogus", json!({})), script) }).await;

        let error = result.expect_err("expected an error").to_string();
        assert!(error.contains("no such method"), "{error}");
    }

    #[tokio::test]
    async fn in_flight_request_fails_when_the_server_goes_away() {
        let (client, mut server) = connect();
        let request = tokio::spawn(async move { client.request("slow", json!({})).await });

        // Receiving the whole frame proves the waiter is registered and the write
        // succeeded, so the error below can only come from the reader shutting down.
        server.recv().await;
        drop(server);

        let outcome = timeout(LIMIT, request)
            .await
            .expect("request must not hang once the server is gone")
            .expect("request task panicked");
        let error = outcome.expect_err("expected an error").to_string();
        assert!(error.contains("closed before it responded"), "{error}");
    }

    #[tokio::test]
    async fn shutdown_sends_shutdown_then_exit_and_waits_for_the_server_to_go() {
        let (client, mut server) = connect();

        let script = async {
            let request = server.recv().await;
            assert_eq!(request["method"], "shutdown");
            server.reply(&request, json!(null)).await;

            let notification = server.recv().await;
            assert_eq!(notification["method"], "exit");
            assert!(notification.get("id").is_none());
            drop(server);
        };
        let (outcome, ()) = within(async { tokio::join!(client.shutdown(LIMIT), script) }).await;
        outcome.expect("a server that follows the protocol shuts down cleanly");
    }

    #[tokio::test]
    async fn shutdown_gives_up_on_a_server_that_does_not_answer() {
        let (client, _server) = connect();

        let grace = Duration::from_millis(50);
        let error = within(client.shutdown(grace)).await.unwrap_err();
        assert!(
            error.to_string().contains("did not shut down within"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn closed_resolves_when_the_server_goes_away_and_not_before() {
        let (client, server) = connect();

        let too_early = timeout(Duration::from_millis(50), client.closed()).await;
        assert!(
            too_early.is_err(),
            "closed() resolved while still connected"
        );

        drop(server);
        within(client.closed()).await;
        // By now the pending map is closed too, so a request fails at once.
        let error = client.request("late", json!({})).await.unwrap_err();
        assert!(
            error.to_string().contains("connection is closed"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn request_after_the_reader_has_ended_fails_without_waiting() {
        let (client, server) = connect();
        drop(server);

        timeout(LIMIT, async {
            while !lock(&client.pending).closed {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader should notice the closed stream");

        let error = client
            .request("late", json!({}))
            .await
            .expect_err("expected an error")
            .to_string();
        assert!(error.contains("connection is closed"), "{error}");
        assert!(lock(&client.pending).waiters.is_empty());
    }

    #[tokio::test]
    async fn unanswered_request_times_out_and_is_cancelled() {
        let (mut client, mut server) = connect();
        client.set_request_timeout(Duration::from_millis(50));

        let error = within(client.request("stuck", json!({})))
            .await
            .expect_err("expected a timeout")
            .to_string();
        assert!(error.contains("did not answer stuck"), "{error}");
        assert!(lock(&client.pending).waiters.is_empty());

        let request = within(server.recv()).await;
        let cancel = within(server.recv()).await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], request["id"]);
    }

    #[test]
    fn server_requests_get_a_reply_and_notifications_do_not() {
        let acknowledged = reply_to_server_request(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "window/workDoneProgress/create",
            "params": { "token": "t" }
        }));
        assert_eq!(
            acknowledged,
            Some(json!({ "jsonrpc": "2.0", "id": 4, "result": null }))
        );

        let refreshed = reply_to_server_request(&json!({
            "jsonrpc": "2.0", "id": 5, "method": "workspace/diagnostic/refresh"
        }));
        assert_eq!(refreshed.unwrap()["result"], json!(null));

        let configuration = reply_to_server_request(&json!({
            "jsonrpc": "2.0", "id": "c", "method": "workspace/configuration",
            "params": { "items": [{ "section": "a" }, { "section": "b" }] }
        }));
        assert_eq!(configuration.unwrap()["result"], json!([null, null]));

        let unknown = reply_to_server_request(&json!({
            "jsonrpc": "2.0", "id": 6, "method": "window/showDocument"
        }))
        .unwrap();
        assert_eq!(unknown["id"], 6);
        assert_eq!(unknown["error"]["code"], METHOD_NOT_FOUND);

        let notification = json!({ "jsonrpc": "2.0", "method": "$/progress", "params": {} });
        assert_eq!(reply_to_server_request(&notification), None);
    }

    #[tokio::test]
    async fn server_requests_are_answered_in_the_background() {
        let (mut client, mut server) = connect();
        client.handle_messages_in_background();

        server.notify("$/progress", json!({ "token": "t" })).await;
        server
            .send(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "window/workDoneProgress/create",
                "params": { "token": "t" }
            }))
            .await;

        let reply = within(server.recv()).await;
        assert_eq!(reply, json!({ "jsonrpc": "2.0", "id": 7, "result": null }));
        assert!(client.next_notification().await.is_none());
    }

    struct BrokenWriter;

    impl AsyncWrite for BrokenWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut TaskContext<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn failed_send_does_not_leave_a_waiter_behind() {
        // The read side stays open, so the reader is not what cleans up here.
        let (_server_end, client_end) = tokio::io::duplex(64);
        let client = Client::from_streams(client_end, BrokenWriter);

        let error = client
            .request("unsendable", json!({}))
            .await
            .expect_err("expected an error")
            .to_string();
        assert!(error.contains("failed to send unsendable"), "{error}");
        assert!(lock(&client.pending).waiters.is_empty());
    }
}
