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

    let service = GroundwireServer::new(session.clone(), root)
        .serve(stdio())
        .await?;

    // The agent closing the connection and a signal from whatever launched us
    // both end the same way: rust-analyzer gets a chance to exit properly before
    // the process goes.
    let served = tokio::select! {
        outcome = service.waiting() => Some(outcome.map(drop)),
        signal = termination_signal() => {
            tracing::info!(signal, "stopping");
            None
        }
    };
    session.shutdown(SHUTDOWN_GRACE).await;

    match served {
        Some(outcome) => outcome.context("the MCP connection ended with an error"),
        // Stopped by a signal while stdin is still open. tokio reads stdin on a
        // blocking thread, and the runtime waits for that thread when it is
        // dropped, so returning from main would hang until the agent closed the
        // pipe. Everything that needed an orderly stop has had one.
        None => std::process::exit(0),
    }
}

/// How long rust-analyzer gets to exit by itself before it is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Resolves with the name of the first termination signal received.
#[cfg(unix)]
async fn termination_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        // Without handlers the default action still ends the process.
        tracing::warn!("could not install signal handlers");
        return std::future::pending().await;
    };

    tokio::select! {
        _ = interrupt.recv() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    }
}

#[cfg(not(unix))]
async fn termination_signal() -> &'static str {
    match tokio::signal::ctrl_c().await {
        Ok(()) => "Ctrl-C",
        Err(_) => std::future::pending().await,
    }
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
