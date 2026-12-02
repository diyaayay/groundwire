//! The `initialize → ready` state machine.
//!
//! A language server is not ready when it starts. rust-analyzer has to load the
//! workspace and index it first, and a query sent before that returns an empty or
//! wrong answer without any error. A fixed sleep is a race, so readiness is read
//! from the server's own `$/progress` stream: the indexing pass begins with
//! `"title": "Indexing"`, and the server is ready when that token ends. We key on
//! the title because it is stable and the token string is not.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::lsp::client::Client;

/// Run the handshake, wait until the server is ready for queries, and return the
/// server's `initialize` result.
pub async fn initialize(
    client: &mut Client,
    root_uri: &str,
    ready_timeout: Duration,
) -> Result<Value> {
    // Without `window.workDoneProgress` the server does not send the `$/progress`
    // stream that readiness detection depends on.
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

    client
        .notify("initialized", json!({}))
        .await
        .context("failed to send initialized")?;

    wait_until_indexed(client, ready_timeout).await?;

    Ok(result)
}

/// Consume the notification stream until the server finishes indexing.
///
/// The timeout applies to each wait, so it only fires if the server goes silent.
/// It is a backstop against hanging forever, not a readiness heuristic.
async fn wait_until_indexed(client: &mut Client, per_message_timeout: Duration) -> Result<()> {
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
            // The server waits for this reply before it reports progress.
            "window/workDoneProgress/create" => {
                if let Some(id) = message.get("id") {
                    client.respond(id.clone(), Value::Null).await?;
                }
            }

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

            _ => {}
        }
    }
}
