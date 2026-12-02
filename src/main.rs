//! Binary entry point for the `groundwire` MCP server.
//!
//! Kept thin: the logic lives in the library crate so it can be integration-tested
//! against a real language server. stdout carries the MCP JSON-RPC frames, so every
//! log line goes to stderr.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use groundwire::lsp::client::Client;
use groundwire::lsp::session::{RestartPolicy, Session};
use groundwire::lsp::{lifecycle, uri};
use groundwire::mcp::GroundwireServer;
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tokio::process::Command;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "groundwire starting");

    // Loading the workspace can take minutes. Serve MCP straight away and let
    // tool calls wait for the language server, so the agent's connection is not
    // held up by it. The session also restarts rust-analyzer if it dies.
    let root = std::env::current_dir()?;
    let session = Session::supervise(
        {
            let root = root.clone();
            move || start_rust_analyzer(root.clone())
        },
        RestartPolicy::default(),
    );

    let service = GroundwireServer::new(session, root).serve(stdio()).await?;
    service.waiting().await?;

    Ok(())
}

/// Start rust-analyzer on `root` and return once it is ready for queries.
async fn start_rust_analyzer(root: PathBuf) -> Result<Client> {
    let root_uri = uri::from_path(&root)?;

    tracing::info!("starting rust-analyzer and waiting for it to index the workspace…");
    let mut client = Client::spawn(Command::new("rust-analyzer"))?;
    lifecycle::initialize(&mut client, &root_uri, Duration::from_secs(120))
        .await
        .context("rust-analyzer never became ready")?;
    tracing::info!("rust-analyzer ready");

    client.handle_messages_in_background();
    Ok(client)
}
