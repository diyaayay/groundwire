//! End-to-end integration test: spawn the real `groundwire` binary, speak MCP to
//! it over stdio, and verify `find_definition` resolves a real symbol through live
//! rust-analyzer.
//!
//! This is the test that exercises *everything* at once — the MCP server, the LSP
//! client actor, the readiness lifecycle, and rust-analyzer itself — the way an
//! agent actually uses it. Unlike the `transport` unit tests (pure, instant), this
//! one:
//!
//! - **requires `rust-analyzer` on `PATH`** — it *skips* (does not fail) without it,
//!   so the suite stays green on machines that don't have it;
//! - **is slow** (~tens of seconds): the server indexes this workspace before it
//!   answers, on purpose. That's the price of a *correct* answer instead of a racy one.
//!
//! We assert the *shape* of the result (a real `path:line:col` inside this repo),
//! not exact coordinates — those shift as the source is edited, and the point of
//! the test is that the whole pipeline works, not that a symbol lives on a fixed line.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// True if `rust-analyzer` can be executed. Used to skip rather than fail when the
/// language server isn't installed.
fn rust_analyzer_available() -> bool {
    Command::new("rust-analyzer")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Zero-based `(line, character)` of the first occurrence of `needle`, with
/// `character` counted in UTF-16 code units (the LSP default position encoding).
fn find_position(text: &str, needle: &str) -> Option<(u32, u32)> {
    let byte_index = text.find(needle)?;
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (i, ch) in text.char_indices() {
        if i >= byte_index {
            break;
        }
        if ch == '\n' {
            line += 1;
            line_start = i + ch.len_utf8();
        }
    }
    let character = text[line_start..byte_index].encode_utf16().count() as u32;
    Some((line, character))
}

#[test]
fn find_definition_resolves_a_real_symbol_over_mcp() {
    if !rust_analyzer_available() {
        eprintln!("skipping: `rust-analyzer` not found on PATH");
        return;
    }

    let manifest_dir = env!("CARGO_MANIFEST_DIR");

    // We ask "where is `GroundwireServer`, used in main.rs, defined?" — a call site,
    // located by search so the test survives edits to the file.
    let main_rs =
        std::fs::read_to_string(format!("{manifest_dir}/src/main.rs")).expect("read src/main.rs");
    let (line, character) = find_position(&main_rs, "GroundwireServer::new")
        .expect("`GroundwireServer::new` in main.rs");

    // The MCP conversation: initialize, initialized, list tools, call find_definition.
    let requests = [
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0" }
            }
        }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {
                "name": "find_definition",
                "arguments": {
                    // Positions in the tool are 1-based; convert from our 0-based find.
                    "file_path": "src/main.rs",
                    "line": line + 1,
                    "character": character + 1
                }
            }
        }),
    ];

    // Spawn the real binary in this repo, so it indexes *this* workspace.
    let mut child = Command::new(env!("CARGO_BIN_EXE_groundwire"))
        .current_dir(manifest_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn groundwire binary");

    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = child.stdout.take().expect("child stdout");

    // Read stdout on a thread so we can enforce a timeout instead of hanging forever.
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        let _ = tx.send(buf);
    });

    // Send every message as one newline-delimited JSON line, then close stdin — the
    // EOF tells the server to finish and exit, which ends the reader's `read_to_string`.
    for request in &requests {
        writeln!(stdin, "{request}").expect("write request");
    }
    drop(stdin);

    let output = match rx.recv_timeout(Duration::from_secs(180)) {
        Ok(output) => output,
        Err(_) => {
            let _ = child.kill();
            panic!(
                "timed out waiting for groundwire (rust-analyzer indexing too slow, or it hung)"
            );
        }
    };
    let _ = child.wait();
    let _ = reader.join();

    // Parse the newline-delimited responses and index them by id.
    let mut by_id: std::collections::HashMap<u64, Value> = std::collections::HashMap::new();
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let message: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("non-JSON line from server: {line:?} ({e})"));
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            by_id.insert(id, message);
        }
    }

    // tools/list must advertise find_definition.
    let tools = by_id
        .get(&2)
        .and_then(|m| m.pointer("/result/tools"))
        .and_then(Value::as_array)
        .expect("tools/list result");
    assert!(
        tools
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some("find_definition")),
        "find_definition not listed in tools/list; got: {tools:?}"
    );

    // tools/call must return a real location inside this repo.
    let text = by_id
        .get(&3)
        .and_then(|m| m.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .expect("find_definition result text");
    assert!(
        text.starts_with("src/") && text.contains(".rs:"),
        "expected a `src/...rs:line:col` location, got: {text:?}"
    );
}
