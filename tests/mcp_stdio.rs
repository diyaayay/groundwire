//! End-to-end test: spawn the real `groundwire` binary, speak MCP to it over stdio,
//! and check that `find_definition` resolves a symbol through live rust-analyzer.
//!
//! It needs `rust-analyzer` on `PATH` and skips without it. It is slow, because the
//! server indexes this workspace before it answers.
//!
//! The assertion is on the shape of the result (a `path:line:col` inside this repo),
//! because exact coordinates move whenever the source is edited.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// True if `rust-analyzer` runs and exits cleanly. Used to skip rather than fail
/// when the language server isn't installed. The exit status matters: a rustup
/// proxy for a component that isn't installed starts fine and then exits non-zero.
fn rust_analyzer_available() -> bool {
    Command::new("rust-analyzer")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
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

    // A call site in main.rs, found by search so the test survives edits to the file.
    let main_rs =
        std::fs::read_to_string(format!("{manifest_dir}/src/main.rs")).expect("read src/main.rs");
    let (line, character) = find_position(&main_rs, "GroundwireServer::new")
        .expect("`GroundwireServer::new` in main.rs");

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
                    // The tool takes 1-based positions.
                    "file_path": "src/main.rs",
                    "line": line + 1,
                    "character": character + 1
                }
            }
        }),
    ];

    let mut child = Command::new(env!("CARGO_BIN_EXE_groundwire"))
        .current_dir(manifest_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn groundwire binary");

    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = child.stdout.take().expect("child stdout");

    // Read stdout on a thread so the test can time out instead of hanging.
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        let _ = tx.send(buf);
    });

    // Closing stdin tells the server to exit, which ends the reader's `read_to_string`.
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

    let mut by_id: std::collections::HashMap<u64, Value> = std::collections::HashMap::new();
    for line in output.lines().filter(|l| !l.trim().is_empty()) {
        let message: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("non-JSON line from server: {line:?} ({e})"));
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            by_id.insert(id, message);
        }
    }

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
