//! Ask rust-analyzer where a symbol is defined, using the library directly.
//!
//! The query is the call to `write_message(` in `src/lsp/client.rs`. A correct
//! answer points at its definition in `src/lsp/transport.rs`.
//!
//! ```sh
//! cargo run --example definition
//! ```

use std::time::Duration;

use anyhow::{Context, Result};
use groundwire::lsp::client::Client;
use groundwire::lsp::{lifecycle, uri};
use serde_json::{Value, json};
use tokio::process::Command;

#[tokio::main]
async fn main() -> Result<()> {
    let root = std::env::current_dir()?;
    let root_uri = uri::from_path(&root)?;

    // Found by searching the text, so the example survives edits to the file.
    let target_rel = "src/lsp/client.rs";
    let needle = "write_message(";

    let target_path = root.join(target_rel);
    let source = std::fs::read_to_string(&target_path)
        .with_context(|| format!("could not read {target_rel}"))?;
    let file_uri = uri::from_path(&target_path)?;

    let (line, character) = find_position(&source, needle)
        .with_context(|| format!("`{needle}` not found in {target_rel}"))?;
    eprintln!(
        "? asking: what is defined at {target_rel}:{}:{}",
        line + 1,
        character + 1
    );

    let mut client = Client::spawn(Command::new("rust-analyzer"))?;
    eprintln!("… initializing rust-analyzer and waiting for indexing (no fixed sleep) …");
    lifecycle::initialize(&mut client, &root_uri, Duration::from_secs(120))
        .await
        .context("server never became ready")?;
    eprintln!("✓ server ready\n");

    client
        .notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": file_uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": source
                }
            }),
        )
        .await?;

    let result = client
        .request(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": file_uri },
                "position": { "line": line, "character": character }
            }),
        )
        .await
        .context("definition request failed")?;

    match first_location(&result) {
        Some(location) => {
            let location_uri = location["uri"].as_str().unwrap_or("<unknown>");
            let l = location["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
            let c = location["range"]["start"]["character"]
                .as_u64()
                .unwrap_or(0)
                + 1;
            let shown = match uri::to_path(location_uri) {
                Some(path) => path
                    .strip_prefix(&root)
                    .unwrap_or(&path)
                    .display()
                    .to_string(),
                None => location_uri.to_string(),
            };
            println!("→ `write_message` is defined at:\n    {shown}:{l}:{c}");
        }
        None => {
            println!(
                "no definition returned. raw result:\n{}",
                to_pretty(&result)
            );
        }
    }

    client.shutdown(Duration::from_secs(5)).await?;
    Ok(())
}

/// Zero-based `(line, character)` of the first occurrence of `needle`, with
/// `character` in UTF-16 code units, the LSP default position encoding.
fn find_position(text: &str, needle: &str) -> Option<(u32, u32)> {
    let byte_index = text.find(needle)?;

    let mut line = 0u32;
    let mut line_start_byte = 0usize;
    for (i, ch) in text.char_indices() {
        if i >= byte_index {
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start_byte = i + ch.len_utf8();
        }
    }

    let character = text[line_start_byte..byte_index].encode_utf16().count() as u32;
    Some((line, character))
}

/// A definition response is a single `Location`, an array of them, or `null`.
fn first_location(result: &Value) -> Option<&Value> {
    match result {
        Value::Array(items) => items.first(),
        Value::Object(_) => Some(result),
        _ => None,
    }
}

fn to_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}
