//! Spawn `rust-analyzer`, complete the `initialize` handshake using only the
//! framing layer, and print the raw `initialize` result.
//!
//! It does not wait for indexing or issue a query. See `definition.rs` for that.
//!
//! ```sh
//! cargo run --example handshake
//! ```

use std::process::Stdio;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::io::BufReader;
use tokio::process::Command;

use groundwire::lsp::transport::{read_message, write_message};
use groundwire::lsp::uri;

#[tokio::main]
async fn main() -> Result<()> {
    let mut child = Command::new("rust-analyzer")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("failed to spawn `rust-analyzer` — is it installed and on PATH?")?;

    let mut server_stdin = child.stdin.take().context("child had no stdin")?;
    let server_stdout = child.stdout.take().context("child had no stdout")?;

    let mut reader = BufReader::new(server_stdout);

    let root_path = std::env::current_dir()?;
    let root_uri = uri::from_path(&root_path)?;

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {},
            "workspaceFolders": [{
                "uri": root_uri,
                "name": "groundwire"
            }]
        }
    });

    eprintln!("→ sending initialize …");
    write_message(&mut server_stdin, &initialize)
        .await
        .context("failed to send initialize")?;

    // The server may send notifications before the response, so match on `id`
    // instead of assuming the first frame is the answer.
    loop {
        match read_message(&mut reader).await? {
            Some(message) => {
                if message.get("id") == Some(&json!(1)) {
                    println!("{}", serde_json::to_string_pretty(&message)?);
                    break;
                }

                let kind = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("(a response with a different id)");
                eprintln!("… skipping server message: {kind}");
            }
            None => {
                anyhow::bail!("rust-analyzer closed its output before replying to initialize");
            }
        }
    }

    eprintln!("✓ got initialize result — killing rust-analyzer");
    child.kill().await.context("failed to stop rust-analyzer")?;

    Ok(())
}
