//! End-to-end test: spawn the real `groundwire` binary, speak MCP to it over stdio,
//! and check that `find_definition` resolves a symbol through live rust-analyzer.
//!
//! It needs `rust-analyzer` on `PATH` and skips without it. It is slow, because the
//! server indexes this workspace before it answers.
//!
//! The assertion is on the shape of the result (a `path:line:col` inside this repo),
//! because exact coordinates move whenever the source is edited.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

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

/// The `groundwire` binary under test, spoken to one message at a time.
struct Server {
    child: Child,
    stdin: ChildStdin,
    messages: mpsc::Receiver<Value>,
    deadline: Instant,
}

impl Server {
    fn spawn(workspace: &str, time_limit: Duration) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_groundwire"))
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn groundwire binary");

        let stdin = child.stdin.take().expect("child stdin");
        let stdout = child.stdout.take().expect("child stdout");

        // Read stdout on a thread so the test can time out instead of hanging.
        let (tx, messages) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let message: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("non-JSON line from server: {line:?} ({e})"));
                if tx.send(message).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            stdin,
            messages,
            deadline: Instant::now() + time_limit,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").expect("write to groundwire");
    }

    /// Send a request and return the response with the same id.
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            let message = self
                .messages
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("no response to {method} (id {id}) in time"));
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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

    let mut server = Server::spawn(manifest_dir, Duration::from_secs(180));

    server.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "integration-test", "version": "0" }
        }),
    );
    server.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let listed = server.request(2, "tools/list", json!({}));
    let tools = listed
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools/list result");
    assert!(
        tools
            .iter()
            .any(|t| t.get("name").and_then(Value::as_str) == Some("find_definition")),
        "find_definition not listed in tools/list; got: {tools:?}"
    );

    // Ask the way an agent would: a call that arrives while the language server is
    // still starting says so, and the caller tries again.
    let mut id = 3;
    let text = loop {
        let response = server.request(
            id,
            "tools/call",
            json!({
                "name": "find_definition",
                "arguments": {
                    // The tool takes 1-based positions.
                    "file_path": "src/main.rs",
                    "line": line + 1,
                    "character": character + 1
                }
            }),
        );
        let text = response
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("find_definition returned no text: {response}"))
            .to_owned();

        if !text.contains("still starting") {
            break text;
        }
        assert!(
            Instant::now() < server.deadline,
            "server never became ready"
        );
        thread::sleep(Duration::from_secs(1));
        id += 1;
    };

    assert!(
        text.starts_with("src/") && text.contains(".rs:"),
        "expected a `src/...rs:line:col` location, got: {text:?}"
    );
}
