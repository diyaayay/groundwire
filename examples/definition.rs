//! The payoff: ask rust-analyzer "where is this defined?" and get a real answer.
//!
//! This ties Phase 2 together — [`Client`] (the actor) drives the conversation,
//! [`lifecycle::initialize`] waits until indexing is genuinely done, and only then
//! do we issue a `textDocument/definition` query. The symbol we ask about is a
//! call to `write_message(` inside `src/lsp/client.rs`; a correct answer resolves
//! it to its definition in `src/lsp/transport.rs`. groundwire understanding its
//! own source is a fitting first real query.
//!
//! ```sh
//! cargo run --example definition
//! ```

use std::time::Duration;

use anyhow::{Context, Result};
use groundwire::lsp::client::Client;
use groundwire::lsp::lifecycle;
use serde_json::{Value, json};
use tokio::process::Command;

#[tokio::main]
async fn main() -> Result<()> {
    let root = std::env::current_dir()?;
    let root_uri = format!("file://{}", root.display());

    // The file and symbol we'll ask about. We locate the symbol by *searching the
    // text* rather than hard-coding a line number, so this keeps working as the
    // file is edited.
    let target_rel = "src/lsp/client.rs";
    let needle = "write_message(";

    let target_path = root.join(target_rel);
    let source = std::fs::read_to_string(&target_path)
        .with_context(|| format!("could not read {target_rel}"))?;
    let file_uri = format!("file://{}", target_path.display());

    let (line, character) = find_position(&source, needle)
        .with_context(|| format!("`{needle}` not found in {target_rel}"))?;
    eprintln!(
        "? asking: what is defined at {target_rel}:{}:{}",
        line + 1,
        character + 1
    );

    // --- Bring the server up and wait until it can actually answer. ---
    let mut client = Client::spawn(Command::new("rust-analyzer"))?;
    eprintln!("… initializing rust-analyzer and waiting for indexing (no fixed sleep) …");
    lifecycle::initialize(&mut client, &root_uri, Duration::from_secs(120))
        .await
        .context("server never became ready")?;
    eprintln!("✓ server ready\n");

    // Tell the server about the file we're querying (its on-disk contents).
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

    // --- The actual query. ---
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

    // rust-analyzer answers with a `Location` or an array of them:
    // `{ "uri": "...", "range": { "start": {line,character}, "end": {...} } }`.
    match first_location(&result) {
        Some(location) => {
            let uri = location["uri"].as_str().unwrap_or("<unknown>");
            let l = location["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
            let c = location["range"]["start"]["character"]
                .as_u64()
                .unwrap_or(0)
                + 1;
            let file = uri.strip_prefix("file://").unwrap_or(uri);
            let shown = file
                .strip_prefix(&format!("{}/", root.display()))
                .unwrap_or(file);
            println!("→ `write_message` is defined at:\n    {shown}:{l}:{c}");
        }
        None => {
            println!(
                "no definition returned. raw result:\n{}",
                to_pretty(&result)
            );
        }
    }

    client.kill().await?;
    Ok(())
}

/// Locate the first occurrence of `needle` as a zero-based `(line, character)`
/// LSP position. `character` counts **UTF-16 code units**, per the LSP default
/// `positionEncoding` — for ASCII source it equals the column, but computing it
/// correctly is what makes this robust for any file.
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

/// The definition response is either a single `Location` object or an array of
/// them. Return the first either way.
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
