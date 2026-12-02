//! Binary entry point for the `groundwire` MCP server.
//!
//! Kept thin: the logic lives in the library crate so it can be integration-tested
//! against a real language server. stdout carries the MCP JSON-RPC frames, so every
//! log line goes to stderr.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use groundwire::lsp::client::Client;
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

    // Index once before serving, so tool calls never race the indexer. The cost is
    // that the MCP connection is not accepted until indexing finishes.
    let root = std::env::current_dir()?;
    let client = Arc::new(start_rust_analyzer(&root).await?);

    let service = GroundwireServer::new(client, root).serve(stdio()).await?;
    service.waiting().await?;

    Ok(())
}

/// Start rust-analyzer on `root` and return once it is ready for queries.
async fn start_rust_analyzer(root: &Path) -> Result<Client> {
    let root_uri = uri::from_path(root)?;

    tracing::info!("starting rust-analyzer and waiting for it to index the workspace…");
    let mut client = Client::spawn(Command::new("rust-analyzer"))?;
    lifecycle::initialize(&mut client, &root_uri, Duration::from_secs(120))
        .await
        .context("rust-analyzer never became ready")?;
    tracing::info!("rust-analyzer ready");

    client.handle_messages_in_background();
    Ok(client)
}
