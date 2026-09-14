//! Binary entry point for the `groundwire` MCP server.
//!
//! Intentionally thin: all real logic lives in the `groundwire` library crate so
//! it can be integration-tested against a real language server. Two rules shape
//! this file:
//!   1. **stdout is sacred** — it carries the MCP JSON-RPC frames. Every
//!      human-facing log line goes to **stderr** via `tracing`.
//!   2. The process is a long-lived server: start, serve tools over stdio, and
//!      run until the client (Claude Code) disconnects.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use groundwire::lsp::client::Client;
use groundwire::lsp::lifecycle;
use groundwire::mcp::GroundwireServer;
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tokio::process::Command;
use tracing_subscriber::EnvFilter;

// `#[tokio::main]` turns this `async fn` into a normal `fn main` that spins up the
// Tokio runtime and blocks on our future. It only compiles because we enabled the
// `macros` + `rt-multi-thread` features earlier — the Cargo features lesson, made
// concrete.
#[tokio::main]
async fn main() -> Result<()> {
    // Logs → STDERR, so they can never corrupt the MCP JSON-RPC stream on STDOUT.
    // `RUST_LOG=groundwire=debug` (etc.) tunes verbosity at runtime; if it's unset
    // we default to `info`.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    tracing::info!(version = env!("CARGO_PKG_VERSION"), "groundwire starting");

    // Bring rust-analyzer up and index the workspace ONCE, before we start serving.
    // A warm, already-indexed server means tool calls answer immediately instead of
    // racing the indexer. (Trade-off: MCP connect is delayed until indexing finishes;
    // lazy/background init for large workspaces is a later robustness refinement.)
    let root = std::env::current_dir()?;
    let root_uri = format!("file://{}", root.display());

    tracing::info!("starting rust-analyzer and waiting for it to index the workspace…");
    let mut client = Client::spawn(Command::new("rust-analyzer"))?;
    lifecycle::initialize(&mut client, &root_uri, Duration::from_secs(120))
        .await
        .context("rust-analyzer never became ready")?;
    tracing::info!("rust-analyzer ready — serving MCP");

    // Readiness was the last time we needed to read the notification stream. Hand it
    // to a background drainer so it can't grow unbounded over a long-lived session,
    // then share the client read-only across tool calls (see `mcp::server` — no Mutex).
    client.drain_notifications();
    let client = Arc::new(client);

    // Serve MCP over stdio: `stdio()` is (stdin, stdout); `.serve()` runs the
    // `initialize` handshake and returns once connected; `.waiting()` blocks until
    // the client (Claude Code) disconnects. stdout now belongs to the protocol —
    // which is exactly why every log line above goes to stderr.
    let service = GroundwireServer::new(client, root).serve(stdio()).await?;
    service.waiting().await?;

    Ok(())
}
