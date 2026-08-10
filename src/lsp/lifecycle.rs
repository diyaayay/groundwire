//! The `initialize → ready` state machine.
//!
//! This is the layer that makes groundwire's answers *trustworthy*. A language
//! server is not ready the instant it starts: rust-analyzer must fetch metadata,
//! build the crate graph, scan roots, and **index** before a query like
//! `textDocument/definition` returns correct results. Ask too early and you get an
//! empty or wrong answer — silently. The naive fix, `sleep(5)`, is a race: too
//! short on a big project, wastefully long on a small one, and never *correct*.
//!
//! The correct fix is to listen to the server tell us when it's done. LSP has a
//! progress protocol for exactly this:
//!
//! - The server first asks permission for a progress "token" via a
//!   `window/workDoneProgress/create` **request** (which we must answer).
//! - It then streams `$/progress` **notifications** for that token, each a
//!   `value` of kind `begin` → `report`* → `end`.
//!
//! rust-analyzer emits a whole sequence of these during startup (`Fetching`,
//! `Building CrateGraph`, `Roots Scanned`, …). The one that matters is the
//! indexing pass, whose `begin` carries `"title": "Indexing"`. When *that*
//! token reaches `end`, the server can answer semantic queries. We key on the
//! **title**, not the raw token string, because the title is the stable signal.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::lsp::client::Client;

/// Run the full readiness handshake and return the server's `initialize` result
/// (its advertised capabilities).
///
/// Steps: send `initialize`, send the `initialized` notification, then block in
/// [`wait_until_indexed`] until the server signals indexing is complete. On
/// return, the server is ready for real queries.
pub async fn initialize(
    client: &mut Client,
    root_uri: &str,
    ready_timeout: Duration,
) -> Result<Value> {
    // Declare the capabilities we rely on. `window.workDoneProgress: true` is the
    // important one here — without it, the server won't send the `$/progress`
    // stream we depend on to detect readiness.
    let result = client
        .request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "window": { "workDoneProgress": true },
                    "textDocument": {
                        "definition": { "dynamicRegistration": false }
                    }
                },
                "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }]
            }),
        )
        .await
        .context("initialize request failed")?;

    // The handshake is a three-beat: our `initialize` request, the server's
    // response (above), then our `initialized` notification. Only after this does
    // the server begin its background work — and its progress reporting.
    client
        .notify("initialized", json!({}))
        .await
        .context("failed to send initialized")?;

    wait_until_indexed(client, ready_timeout).await?;

    Ok(result)
}

/// Consume the notification stream until the server finishes indexing.
///
/// The state we track is deliberately tiny: the token of the in-flight
/// "Indexing" progress. We learn it from the `begin` message (whose `title` is
/// `"Indexing"`) and declare ready when we see that same token's `end`.
///
/// The `timeout` guards each wait: if the server goes completely silent for that
/// long, we give up rather than hang forever. It is a *safety backstop*, not a
/// readiness heuristic — readiness itself comes from the `end` signal.
async fn wait_until_indexed(client: &mut Client, per_message_timeout: Duration) -> Result<()> {
    // The one piece of state: which token is the indexing pass (once we've seen it
    // begin). `None` until then.
    let mut indexing_token: Option<Value> = None;

    loop {
        let message = match timeout(per_message_timeout, client.next_notification()).await {
            Ok(Some(message)) => message,
            Ok(None) => bail!("language server closed the connection before indexing finished"),
            Err(_elapsed) => {
                bail!("timed out after {per_message_timeout:?} waiting for indexing progress")
            }
        };

        match message["method"].as_str().unwrap_or("") {
            // The server asks to use a progress token. We must answer, echoing its
            // request id, or it will wait on us. An empty (`null`) result = "granted".
            "window/workDoneProgress/create" => {
                if let Some(id) = message.get("id") {
                    client.respond(id.clone(), Value::Null).await?;
                }
            }

            // A progress update. We care about two transitions on the Indexing token.
            "$/progress" => {
                let params = &message["params"];
                let token = &params["token"];
                let value = &params["value"];

                match value["kind"].as_str().unwrap_or("") {
                    "begin" if value["title"].as_str() == Some("Indexing") => {
                        tracing::info!(%token, "indexing started");
                        indexing_token = Some(token.clone());
                    }
                    "end" if Some(token) == indexing_token.as_ref() => {
                        tracing::info!(%token, "indexing complete — server is ready");
                        return Ok(());
                    }
                    _ => {}
                }
            }

            // Everything else (log messages, other server requests) is irrelevant to
            // readiness — ignore it and keep draining.
            _ => {}
        }
    }
}
