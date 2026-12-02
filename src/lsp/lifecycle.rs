//! The `initialize → ready` state machine.
//!
//! A language server is not ready when it starts. rust-analyzer has to load the
//! workspace and index it first, and a query sent before that returns an empty or
//! wrong answer without any error. A fixed sleep is a race, so readiness is read
//! from what the server reports about itself.
//!
//! The preferred signal is rust-analyzer's `experimental/serverStatus`
//! notification. Its `quiescent` flag is true only when no background work is
//! left that could change an answer. One indexing pass ending is not enough,
//! because the workspace can be reloaded and indexed again once build scripts and
//! proc macros have been built.
//!
//! A server that never sends a status falls back to the `$/progress` stream: the
//! pass titled "Indexing" has to end. We key on the title because it is stable
//! and the token string is not.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::lsp::client::Client;

/// Run the handshake, wait until the server is ready for queries, and return the
/// server's `initialize` result.
///
/// `silence_timeout` bounds how long the server may go without sending anything
/// while we wait. It is a backstop against hanging forever, not a readiness
/// heuristic: a large workspace that keeps reporting progress is never cut off.
pub async fn initialize(
    client: &mut Client,
    root_uri: &str,
    silence_timeout: Duration,
) -> Result<Value> {
    // Both readiness signals are opt-in. Without these two capabilities the
    // server sends neither `$/progress` nor `experimental/serverStatus`.
    let result = client
        .request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "window": { "workDoneProgress": true },
                    "experimental": { "serverStatusNotification": true },
                    "textDocument": {
                        "definition": { "dynamicRegistration": false }
                    }
                },
                "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }]
            }),
        )
        .await
        .context("initialize request failed")?;

    client
        .notify("initialized", json!({}))
        .await
        .context("failed to send initialized")?;

    wait_until_ready(client, silence_timeout).await?;

    Ok(result)
}

async fn wait_until_ready(client: &mut Client, silence_timeout: Duration) -> Result<()> {
    let mut readiness = Readiness::default();

    loop {
        let message = match timeout(silence_timeout, client.next_notification()).await {
            Ok(Some(message)) => message,
            Ok(None) => bail!("language server closed the connection before it was ready"),
            Err(_elapsed) => {
                bail!("language server sent nothing for {silence_timeout:?} while starting up")
            }
        };

        // rust-analyzer asks to create each progress token and waits for the reply
        // before it reports on it.
        client.answer_server_request(&message).await?;

        if readiness.observe(&message)? {
            return Ok(());
        }
    }
}

/// What the startup messages seen so far say about readiness.
#[derive(Default)]
struct Readiness {
    /// Once the server has sent any status, only a quiescent status counts.
    status_seen: bool,
    /// Token of the indexing pass in flight, for servers that send no status.
    indexing_token: Option<Value>,
}

impl Readiness {
    /// Feed one server message in. Returns `true` once the server is ready.
    fn observe(&mut self, message: &Value) -> Result<bool> {
        let params = &message["params"];

        match message["method"].as_str().unwrap_or("") {
            "experimental/serverStatus" => {
                self.status_seen = true;
                if params["quiescent"].as_bool() != Some(true) {
                    return Ok(false);
                }

                let detail = params["message"].as_str().unwrap_or("no details given");
                match params["health"].as_str() {
                    // Settled and broken: waiting longer will not fix it, and
                    // answers from a workspace that failed to load are not reliable.
                    Some("error") => bail!("language server failed to start cleanly: {detail}"),
                    Some("warning") => {
                        tracing::warn!(detail, "language server is ready, with warnings");
                    }
                    _ => tracing::info!("language server is ready"),
                }
                Ok(true)
            }

            "$/progress" => {
                let token = &params["token"];
                let value = &params["value"];

                match value["kind"].as_str().unwrap_or("") {
                    "begin" if value["title"].as_str() == Some("Indexing") => {
                        tracing::info!(%token, "indexing started");
                        self.indexing_token = Some(token.clone());
                        Ok(false)
                    }
                    "end" if Some(token) == self.indexing_token.as_ref() => {
                        self.indexing_token = None;
                        if self.status_seen {
                            return Ok(false);
                        }
                        tracing::info!(%token, "indexing complete, server is ready");
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            }

            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::time::timeout;

    use super::{Readiness, initialize};
    use crate::lsp::testing::{FakeServer, connect};

    const LIMIT: Duration = Duration::from_secs(5);

    fn status(health: &str, quiescent: bool, message: Option<&str>) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": { "health": health, "quiescent": quiescent, "message": message }
        })
    }

    fn progress(token: &str, value: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "$/progress",
            "params": { "token": token, "value": value }
        })
    }

    fn begin(token: &str, title: &str) -> Value {
        progress(token, json!({ "kind": "begin", "title": title }))
    }

    fn end(token: &str) -> Value {
        progress(token, json!({ "kind": "end" }))
    }

    #[test]
    fn without_status_the_indexing_pass_ending_means_ready() {
        let mut readiness = Readiness::default();

        assert!(!readiness.observe(&begin("fetch", "Fetching")).unwrap());
        assert!(!readiness.observe(&end("fetch")).unwrap());
        assert!(!readiness.observe(&begin("index", "Indexing")).unwrap());
        let report = progress("index", json!({ "kind": "report" }));
        assert!(!readiness.observe(&report).unwrap());
        assert!(readiness.observe(&end("index")).unwrap());
    }

    #[test]
    fn with_status_only_quiescent_means_ready() {
        let mut readiness = Readiness::default();

        assert!(!readiness.observe(&status("ok", false, None)).unwrap());
        assert!(!readiness.observe(&begin("index", "Indexing")).unwrap());
        // The first pass ending is not enough: the server said it is still busy.
        assert!(!readiness.observe(&end("index")).unwrap());
        assert!(!readiness.observe(&begin("index", "Indexing")).unwrap());
        assert!(!readiness.observe(&end("index")).unwrap());
        assert!(readiness.observe(&status("ok", true, None)).unwrap());
    }

    #[test]
    fn warning_health_is_still_ready() {
        let mut readiness = Readiness::default();
        let message = status("warning", true, Some("proc macro failed to build"));
        assert!(readiness.observe(&message).unwrap());
    }

    #[test]
    fn settled_with_error_health_is_a_startup_failure() {
        let mut readiness = Readiness::default();

        // An error while still loading may clear up, so keep waiting.
        assert!(!readiness.observe(&status("error", false, None)).unwrap());

        let error = readiness
            .observe(&status("error", true, Some("failed to load workspace")))
            .expect_err("expected a startup failure")
            .to_string();
        assert!(error.contains("failed to load workspace"), "{error}");
    }

    /// Answer `initialize` and consume `initialized`, returning the request.
    async fn accept_handshake(server: &mut FakeServer) -> Value {
        let request = server.recv().await;
        assert_eq!(request["method"], "initialize");
        server.reply(&request, json!({ "capabilities": {} })).await;
        assert_eq!(server.recv().await["method"], "initialized");
        request
    }

    #[tokio::test]
    async fn initialize_declares_what_it_relies_on_and_waits_for_quiescence() {
        let (mut client, mut server) = connect();

        let script = async {
            let request = accept_handshake(&mut server).await;
            let capabilities = &request["params"]["capabilities"];
            assert_eq!(capabilities["window"]["workDoneProgress"], true);
            assert_eq!(
                capabilities["experimental"]["serverStatusNotification"],
                true
            );

            server.send(status("ok", false, None)).await;
            server
                .send(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "window/workDoneProgress/create",
                    "params": { "token": "index" }
                }))
                .await;
            // The token must be granted before the server reports on it.
            assert_eq!(
                server.recv().await,
                json!({ "jsonrpc": "2.0", "id": 1, "result": null })
            );
            server.send(begin("index", "Indexing")).await;
            server.send(end("index")).await;
            server.send(status("ok", true, None)).await;
        };

        let startup = initialize(&mut client, "file:///workspace", LIMIT);
        let (result, ()) = timeout(LIMIT, async { tokio::join!(startup, script) })
            .await
            .expect("timed out");
        assert_eq!(result.unwrap(), json!({ "capabilities": {} }));
    }

    #[tokio::test]
    async fn server_closing_before_ready_is_an_error() {
        let (mut client, mut server) = connect();

        let script = async {
            accept_handshake(&mut server).await;
            server.send(status("ok", false, None)).await;
            drop(server);
        };

        let startup = initialize(&mut client, "file:///workspace", LIMIT);
        let (result, ()) = timeout(LIMIT, async { tokio::join!(startup, script) })
            .await
            .expect("timed out");
        let error = result.expect_err("expected an error").to_string();
        assert!(error.contains("before it was ready"), "{error}");
    }

    #[tokio::test]
    async fn silent_server_hits_the_silence_timeout() {
        let (mut client, mut server) = connect();

        let script = async {
            accept_handshake(&mut server).await;
        };

        let startup = initialize(&mut client, "file:///workspace", Duration::from_millis(50));
        let (result, ()) = timeout(LIMIT, async { tokio::join!(startup, script) })
            .await
            .expect("timed out");
        let error = result.expect_err("expected a timeout").to_string();
        assert!(error.contains("sent nothing for"), "{error}");
    }
}
