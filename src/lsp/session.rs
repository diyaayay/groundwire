//! A language server that may be starting, running, or being restarted.
//!
//! Loading a workspace takes as long as the workspace is big, sometimes minutes.
//! Whoever serves requests should not have to wait for that before it can answer
//! at all. So the server is launched by a background task, and callers ask the
//! session for the connection at the moment they need it, with a limit on how
//! long they are willing to wait.
//!
//! The same task keeps the server running. When the connection closes it goes
//! back to "starting" and launches a replacement, so a crash looks to callers
//! like a second startup. Restarts back off and are capped, because a server
//! that cannot start should end in a clear error and not in an endless loop.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use crate::lsp::client::Client;
use crate::lsp::documents::Documents;

/// One running language server, with the record of what has been opened on it.
///
/// The two belong together: a document is open on a particular server process,
/// so a new process has to start from an empty record.
pub struct Connection {
    pub client: Client,
    pub documents: Documents,
}

/// How hard to try to keep the language server running.
#[derive(Clone, Copy, Debug)]
pub struct RestartPolicy {
    /// Failures in a row before giving up for good.
    pub max_failures: u32,
    /// Delay before the first retry. It doubles with each further failure.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// A server that ran at least this long was healthy, and its exit starts the
    /// failure count again from zero. A shorter run counts as one more failure in
    /// the same streak. Without this, a server that starts and then crashes
    /// straight away would be restarted forever.
    pub stable_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_failures: 5,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
        }
    }
}

impl RestartPolicy {
    /// The delay after the given number of failures in a row.
    fn backoff(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        self.initial_backoff
            .saturating_mul(1 << doublings)
            .min(self.max_backoff)
    }
}

#[derive(Clone)]
enum State {
    Starting,
    Ready(Arc<Connection>),
    Failed(String),
}

/// Why a caller did not get a connection.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum NotReady {
    /// Worth retrying: the server is starting or being restarted.
    #[error("the language server is still starting up (waited {0:?}); try again shortly")]
    StillStarting(Duration),
    /// Not worth retrying: the session has given up on the server.
    #[error("the language server is unavailable: {0}")]
    Failed(String),
}

/// A handle to a language server that is kept running in the background.
///
/// Cheap to clone. Every clone sees the same state.
#[derive(Clone)]
pub struct Session {
    /// A watch channel, because any number of callers may be waiting at once and a
    /// caller that arrives late still has to see the current state.
    state: watch::Receiver<State>,
    /// Carries the grace period of a requested shutdown to the supervising task.
    stop: Arc<watch::Sender<Option<Duration>>>,
}

/// Grace period for the language server when every `Session` is dropped without
/// an explicit shutdown.
const ABANDONED_GRACE: Duration = Duration::from_secs(5);

/// Keep one language server running: launch it, wait for its connection to
/// close, and launch a replacement. Returns only after giving up, or once every
/// `Session` is gone.
async fn keep_running<L, F>(mut launch: L, policy: RestartPolicy, sender: &watch::Sender<State>)
where
    L: FnMut() -> F,
    F: Future<Output = Result<Client>>,
{
    let mut failures = 0u32;

    loop {
        let reason = match launch().await {
            Ok(client) => {
                let connection = Arc::new(Connection {
                    client,
                    documents: Documents::new(),
                });
                let ready_since = Instant::now();
                // An error means every `Session` is gone: nobody is left to serve.
                if sender.send(State::Ready(connection.clone())).is_err() {
                    return;
                }

                connection.client.closed().await;
                if ready_since.elapsed() >= policy.stable_after {
                    failures = 0;
                }
                "the language server exited".to_owned()
            }
            Err(error) => format!("{error:#}"),
        };

        failures += 1;
        if failures >= policy.max_failures {
            tracing::error!(%reason, failures, "giving up on the language server");
            let _ = sender.send(State::Failed(format!(
                "gave up after {failures} failed attempts in a row, the last one: {reason}"
            )));
            return;
        }

        let delay = policy.backoff(failures);
        tracing::warn!(%reason, failures, ?delay, "language server is down, restarting");
        if sender.send(State::Starting).is_err() {
            return;
        }
        sleep(delay).await;
    }
}

impl Session {
    /// Launch the server with `launch`, relaunch it whenever its connection closes,
    /// and return at once.
    pub fn supervise<L, F>(launch: L, policy: RestartPolicy) -> Self
    where
        L: FnMut() -> F + Send + 'static,
        F: Future<Output = Result<Client>> + Send,
    {
        let (sender, state) = watch::channel(State::Starting);
        let (stop, mut stop_requested) = watch::channel(None);

        tokio::spawn(async move {
            // The block ends the supervising future before shutdown begins, so a
            // launch or a restart in progress is abandoned and cannot race with it.
            let grace = {
                let supervising = keep_running(launch, policy, &sender);
                tokio::pin!(supervising);
                tokio::select! {
                    () = &mut supervising => return,
                    requested = stop_requested.wait_for(Option::is_some) => match requested {
                        Ok(grace) => grace.unwrap_or(ABANDONED_GRACE),
                        // Every `Session` was dropped without asking for a shutdown.
                        Err(_no_sessions) => ABANDONED_GRACE,
                    },
                }
            };

            let running = match &*sender.borrow() {
                State::Ready(connection) => Some(connection.clone()),
                State::Starting | State::Failed(_) => None,
            };
            let _ = sender.send(State::Failed("groundwire is shutting down".to_owned()));

            if let Some(connection) = running
                && let Err(error) = connection.client.shutdown(grace).await
            {
                tracing::warn!(error = %format!("{error:#}"), "language server was killed");
            }
        });

        Self {
            state,
            stop: Arc::new(stop),
        }
    }

    /// Stop supervising and shut the language server down, giving it up to
    /// `grace` to exit by itself. Returns once the server is gone. Calls made
    /// afterwards are told that groundwire is shutting down.
    pub async fn shutdown(&self, grace: Duration) {
        self.stop.send_replace(Some(grace));

        // The supervising task drops its sender when it has finished.
        let mut state = self.state.clone();
        while state.changed().await.is_ok() {}
    }

    /// The connection, waiting up to `wait` for the server to be ready.
    pub async fn connection(&self, wait: Duration) -> Result<Arc<Connection>, NotReady> {
        // Waiting needs `&mut`, and callers share the session through `&self`.
        let mut state = self.state.clone();

        let settled = timeout(wait, state.wait_for(|s| !matches!(s, State::Starting))).await;
        match settled {
            Err(_elapsed) => Err(NotReady::StillStarting(wait)),
            // The sender only goes away without a final state if the task panicked.
            Ok(Err(_sender_dropped)) => Err(NotReady::Failed(
                "the supervising task ended unexpectedly".to_owned(),
            )),
            Ok(Ok(state)) => match &*state {
                State::Ready(connection) => Ok(connection.clone()),
                State::Failed(reason) => Err(NotReady::Failed(reason.clone())),
                State::Starting => Err(NotReady::StillStarting(wait)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use anyhow::{Result, anyhow};
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::{sleep, timeout};

    use super::{Connection, NotReady, RestartPolicy, Session};
    use crate::lsp::client::Client;
    use crate::lsp::testing::{FakeServer, connect};

    const LIMIT: Duration = Duration::from_secs(5);
    const BRIEFLY: Duration = Duration::from_millis(50);

    /// Three tries, almost no delay. `stable_after` of zero treats every run as
    /// healthy, so a server that exits is replaced without limit.
    const QUICK: RestartPolicy = RestartPolicy {
        max_failures: 3,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
        stable_after: Duration::ZERO,
    };

    /// A launcher that connects a fresh fake server on every call. It counts the
    /// calls and hands each server to the test, which can drop one to kill it.
    fn fake_launcher() -> (
        impl FnMut() -> std::future::Ready<Result<Client>> + Send + 'static,
        mpsc::UnboundedReceiver<FakeServer>,
        Arc<AtomicU32>,
    ) {
        let (servers_tx, servers) = mpsc::unbounded_channel();
        let launches = Arc::new(AtomicU32::new(0));
        let counter = launches.clone();

        let launch = move || {
            counter.fetch_add(1, Ordering::SeqCst);
            let (client, server) = connect();
            let _ = servers_tx.send(server);
            std::future::ready(Ok(client))
        };
        (launch, servers, launches)
    }

    /// A client whose fake server stays up for the rest of the test. Dropping the
    /// server would close the connection, and the session would see a crash.
    fn live_client() -> Client {
        let (client, server) = connect();
        std::mem::forget(server);
        client
    }

    /// Wait until the session hands out a connection other than `previous`.
    async fn replacement_for(session: &Session, previous: &Arc<Connection>) -> Arc<Connection> {
        timeout(LIMIT, async {
            loop {
                if let Ok(current) = session.connection(LIMIT).await
                    && !Arc::ptr_eq(&current, previous)
                {
                    return current;
                }
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("no replacement connection appeared")
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let policy = RestartPolicy {
            max_failures: 10,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
        };
        let delays: Vec<u64> = (1..=7).map(|n| policy.backoff(n).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(policy.backoff(u32::MAX), Duration::from_secs(30));
    }

    #[tokio::test]
    async fn caller_gets_the_connection_once_startup_has_finished() {
        let (launch, _servers, launches) = fake_launcher();
        let session = Session::supervise(launch, QUICK);

        assert!(session.connection(LIMIT).await.is_ok());
        // A later caller sees the same settled state without waiting.
        assert!(session.connection(Duration::ZERO).await.is_ok());
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn caller_already_waiting_is_woken_when_startup_finishes() {
        let (finish, finished) = oneshot::channel::<()>();
        let mut finished = Some(finished);
        let session = Session::supervise(
            move || {
                let gate = finished.take();
                async move {
                    if let Some(gate) = gate {
                        gate.await?;
                    }
                    Ok(live_client())
                }
            },
            QUICK,
        );

        let waiting = tokio::spawn({
            let session = session.clone();
            async move { session.connection(LIMIT).await }
        });
        assert_eq!(
            session.connection(BRIEFLY).await.err(),
            Some(NotReady::StillStarting(BRIEFLY))
        );

        finish.send(()).unwrap();
        assert!(waiting.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn caller_gives_up_after_its_wait_while_startup_continues() {
        let session = Session::supervise(pending::<Result<Client>>, QUICK);

        let error = session.connection(BRIEFLY).await.err().unwrap();
        assert_eq!(error, NotReady::StillStarting(BRIEFLY));
        assert!(error.to_string().contains("try again"), "{error}");
    }

    #[tokio::test]
    async fn server_that_dies_is_replaced_by_a_fresh_connection() {
        let (launch, mut servers, launches) = fake_launcher();
        let session = Session::supervise(launch, QUICK);

        let first = session.connection(LIMIT).await.ok().unwrap();
        let uri = "file:///workspace/src/main.rs";
        first
            .documents
            .sync(&first.client, uri, "fn main() {}")
            .await
            .unwrap();

        // Kill the first server.
        drop(servers.recv().await.unwrap());

        let second = replacement_for(&session, &first).await;
        assert_eq!(launches.load(Ordering::SeqCst), 2);

        // The new server has nothing open, so the same file is opened again
        // instead of being treated as already known.
        second
            .documents
            .sync(&second.client, uri, "fn main() {}")
            .await
            .unwrap();
        let mut second_server = servers.recv().await.unwrap();
        let opened = timeout(LIMIT, second_server.recv()).await.unwrap();
        assert_eq!(opened["method"], "textDocument/didOpen");
        assert_eq!(opened["params"]["textDocument"]["version"], 1);
    }

    #[tokio::test]
    async fn caller_during_a_restart_is_told_to_try_again() {
        let (first_server_tx, first_server) = oneshot::channel();
        let mut first_server_tx = Some(first_server_tx);
        let session = Session::supervise(
            move || {
                let first = first_server_tx.take();
                async move {
                    match first {
                        Some(hand_over) => {
                            let (client, server) = connect();
                            let _ = hand_over.send(server);
                            Ok(client)
                        }
                        // The replacement never finishes starting.
                        None => pending().await,
                    }
                }
            },
            QUICK,
        );

        let first = session.connection(LIMIT).await.ok().unwrap();
        drop(first_server.await.unwrap());
        timeout(LIMIT, first.client.closed()).await.unwrap();

        let error = timeout(LIMIT, async {
            loop {
                match session.connection(BRIEFLY).await {
                    Ok(_stale) => sleep(Duration::from_millis(2)).await,
                    Err(error) => return error,
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(error, NotReady::StillStarting(BRIEFLY));
    }

    #[tokio::test]
    async fn launch_that_fails_once_is_retried() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let session = Session::supervise(
            move || {
                let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    if attempt == 1 {
                        return Err(anyhow!("port busy"));
                    }
                    Ok(live_client())
                }
            },
            QUICK,
        );

        assert!(session.connection(LIMIT).await.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn launch_that_keeps_failing_is_given_up_on() {
        let attempts = Arc::new(AtomicU32::new(0));
        let counter = attempts.clone();
        let session = Session::supervise(
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { Err(anyhow!("no Cargo.toml").context("could not load workspace")) }
            },
            QUICK,
        );

        // Every caller gets the same final answer.
        for _ in 0..2 {
            let error = session.connection(LIMIT).await.err().unwrap();
            let NotReady::Failed(reason) = &error else {
                panic!("expected a final failure, got {error}");
            };
            assert!(
                reason.contains("gave up after 3 failed attempts"),
                "{reason}"
            );
            assert!(
                reason.contains("could not load workspace: no Cargo.toml"),
                "{reason}"
            );
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn server_that_keeps_crashing_right_after_startup_is_given_up_on() {
        let (launch, mut servers, launches) = fake_launcher();
        // No run is ever long enough to count as healthy.
        let policy = RestartPolicy {
            stable_after: Duration::from_secs(3600),
            ..QUICK
        };
        let session = Session::supervise(launch, policy);

        // Kill every server as soon as it has started.
        tokio::spawn(async move { while servers.recv().await.is_some() {} });

        let reason = timeout(LIMIT, async {
            loop {
                if let Err(NotReady::Failed(reason)) = session.connection(BRIEFLY).await {
                    return reason;
                }
                sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the session never gave up");
        assert!(reason.contains("the language server exited"), "{reason}");
        assert_eq!(launches.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn shutdown_stops_the_server_politely_and_does_not_restart_it() {
        let (launch, mut servers, launches) = fake_launcher();
        let session = Session::supervise(launch, QUICK);
        session.connection(LIMIT).await.ok().unwrap();

        let mut server = servers.recv().await.unwrap();
        let script = async {
            let request = server.recv().await;
            assert_eq!(request["method"], "shutdown");
            server.reply(&request, serde_json::Value::Null).await;
            assert_eq!(server.recv().await["method"], "exit");
            drop(server);
        };
        let ((), ()) = timeout(LIMIT, async {
            tokio::join!(session.shutdown(LIMIT), script)
        })
        .await
        .expect("shutdown did not finish");

        // Long enough for a restart to have happened, had one been attempted.
        sleep(Duration::from_millis(30)).await;
        assert_eq!(launches.load(Ordering::SeqCst), 1);

        let error = session.connection(LIMIT).await.err().unwrap();
        assert_eq!(
            error,
            NotReady::Failed("groundwire is shutting down".to_owned())
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_forever_for_a_server_that_ignores_it() {
        let (launch, mut servers, _launches) = fake_launcher();
        let session = Session::supervise(launch, QUICK);
        session.connection(LIMIT).await.ok().unwrap();
        let _silent_server = servers.recv().await.unwrap();

        timeout(LIMIT, session.shutdown(BRIEFLY))
            .await
            .expect("shutdown hung on an unresponsive server");
    }

    #[tokio::test]
    async fn shutdown_while_still_starting_abandons_the_launch() {
        let session = Session::supervise(pending::<Result<Client>>, QUICK);

        timeout(LIMIT, session.shutdown(BRIEFLY))
            .await
            .expect("shutdown hung on a launch in progress");

        let error = session.connection(LIMIT).await.err().unwrap();
        assert_eq!(
            error,
            NotReady::Failed("groundwire is shutting down".to_owned())
        );
    }

    #[tokio::test]
    async fn panic_while_launching_is_a_failure_not_a_hang() {
        let session = Session::supervise(
            || async {
                if true {
                    panic!("launch blew up");
                }
                Ok(live_client())
            },
            QUICK,
        );

        let error = session.connection(LIMIT).await.err().unwrap();
        assert!(matches!(error, NotReady::Failed(_)), "{error}");
    }
}
