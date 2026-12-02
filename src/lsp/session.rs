//! A language server that may still be starting.
//!
//! Loading a workspace takes as long as the workspace is big, sometimes minutes.
//! Whoever serves requests should not have to wait for that before it can answer
//! at all. So startup runs as a task, and callers ask the session for the
//! connection at the moment they need it, with a limit on how long they are
//! willing to wait.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::timeout;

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

#[derive(Clone)]
enum State {
    Starting,
    Ready(Arc<Connection>),
    Failed(String),
}

/// Why a caller did not get a connection.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum NotReady {
    /// Worth retrying: startup is still in progress.
    #[error("the language server is still starting up (waited {0:?}); try again shortly")]
    StillStarting(Duration),
    /// Not worth retrying: startup ended in an error.
    #[error("the language server failed to start: {0}")]
    Failed(String),
}

/// A handle to a language server whose startup runs in the background.
///
/// Cheap to clone. Every clone sees the same state.
#[derive(Clone)]
pub struct Session {
    /// A watch channel, because any number of callers may be waiting at once and a
    /// caller that arrives late still has to see the current state.
    state: watch::Receiver<State>,
}

impl Session {
    /// Run `startup` as a task and return at once.
    pub fn start<F>(startup: F) -> Self
    where
        F: Future<Output = Result<Client>> + Send + 'static,
    {
        let (sender, state) = watch::channel(State::Starting);

        tokio::spawn(async move {
            let outcome = match startup.await {
                Ok(client) => State::Ready(Arc::new(Connection {
                    client,
                    documents: Documents::new(),
                })),
                Err(error) => {
                    let reason = format!("{error:#}");
                    tracing::error!(%reason, "language server failed to start");
                    State::Failed(reason)
                }
            };
            // An error here means every `Session` is gone, so nobody is waiting.
            let _ = sender.send(outcome);
        });

        Self { state }
    }

    /// The connection, waiting up to `wait` for startup to finish.
    pub async fn connection(&self, wait: Duration) -> Result<Arc<Connection>, NotReady> {
        // Waiting needs `&mut`, and callers share the session through `&self`.
        let mut state = self.state.clone();

        let settled = timeout(wait, state.wait_for(|s| !matches!(s, State::Starting))).await;
        match settled {
            Err(_elapsed) => Err(NotReady::StillStarting(wait)),
            // The sender only goes away without a final state if the task panicked.
            Ok(Err(_sender_dropped)) => Err(NotReady::Failed(
                "the startup task ended unexpectedly".to_owned(),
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
    use std::time::Duration;

    use anyhow::anyhow;
    use tokio::sync::oneshot;

    use super::{NotReady, Session};
    use crate::lsp::testing::connect;

    const LIMIT: Duration = Duration::from_secs(5);
    const BRIEFLY: Duration = Duration::from_millis(50);

    #[tokio::test]
    async fn caller_gets_the_client_once_startup_has_finished() {
        let session = Session::start(async { Ok(connect().0) });
        assert!(session.connection(LIMIT).await.is_ok());
        // A later caller sees the same settled state without waiting.
        assert!(session.connection(Duration::ZERO).await.is_ok());
    }

    #[tokio::test]
    async fn caller_already_waiting_is_woken_when_startup_finishes() {
        let (finish, finished) = oneshot::channel::<()>();
        let session = Session::start(async move {
            finished.await?;
            Ok(connect().0)
        });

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
        let session = Session::start(pending());

        let error = session.connection(BRIEFLY).await.err().unwrap();
        assert_eq!(error, NotReady::StillStarting(BRIEFLY));
        assert!(error.to_string().contains("try again"), "{error}");
    }

    #[tokio::test]
    async fn failed_startup_reports_its_reason_to_every_caller() {
        let session = Session::start(async {
            Err(anyhow!("no Cargo.toml").context("could not load workspace"))
        });

        for _ in 0..2 {
            let error = session.connection(LIMIT).await.err().unwrap();
            assert_eq!(
                error,
                NotReady::Failed("could not load workspace: no Cargo.toml".to_owned())
            );
        }
    }

    #[tokio::test]
    async fn panic_during_startup_is_a_failure_not_a_hang() {
        let session = Session::start(async { panic!("startup blew up") });

        let error = session.connection(LIMIT).await.err().unwrap();
        assert!(matches!(error, NotReady::Failed(_)), "{error}");
    }
}
