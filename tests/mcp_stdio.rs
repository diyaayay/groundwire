//! End-to-end tests: spawn the real `groundwire` binary, speak MCP to it over
//! stdio, and check the tools against live rust-analyzer on this workspace.
//!
//! They need `rust-analyzer` on `PATH` and skip without it. They are slow, because
//! each one waits for the server to load this workspace.
//!
//! Assertions are on the shape of a result (a `path:line:col` inside this repo),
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
    next_id: u64,
}

impl Server {
    /// Start the binary on this repository and complete the MCP handshake.
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_groundwire"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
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

        let mut server = Self {
            child,
            stdin,
            messages,
            deadline: Instant::now() + Duration::from_secs(180),
            next_id: 1,
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0" }
            }),
        );
        server.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        server
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").expect("write to groundwire");
    }

    /// Send a request and return the response with the same id.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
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

    /// Call a tool the way an agent would: a result that is not `wanted` yet, for
    /// example because the language server is still starting, is tried again.
    fn call_until(&mut self, tool: &str, arguments: Value, wanted: fn(&str) -> bool) -> String {
        loop {
            let response = self.request(
                "tools/call",
                json!({ "name": tool, "arguments": arguments }),
            );
            let text = response
                .pointer("/result/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{tool} returned no text: {response}"))
                .to_owned();

            if wanted(&text) {
                return text;
            }
            assert!(
                Instant::now() < self.deadline,
                "{tool} never gave the wanted result, last: {text:?}"
            );
            thread::sleep(Duration::from_secs(1));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Tool arguments pointing at `GroundwireServer` where main.rs constructs it. The
/// position is found by search so the tests survive edits to the file.
fn server_type_use_site() -> Value {
    let main_rs = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/main.rs"))
        .expect("read src/main.rs");
    let (line, character) = find_position(&main_rs, "GroundwireServer::new")
        .expect("`GroundwireServer::new` in main.rs");

    // The tools take 1-based positions.
    json!({ "file_path": "src/main.rs", "line": line + 1, "character": character + 1 })
}

fn is_location_in_this_repo(text: &str) -> bool {
    text.starts_with("src/") && text.contains(".rs:")
}

#[test]
fn both_tools_are_listed() {
    if !rust_analyzer_available() {
        eprintln!("skipping: `rust-analyzer` not found on PATH");
        return;
    }
    let mut server = Server::start();

    let listed = server.request("tools/list", json!({}));
    let names: Vec<&str> = listed
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("tools/list result")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(names.contains(&"find_definition"), "{names:?}");
    assert!(names.contains(&"find_references"), "{names:?}");
}

#[test]
fn find_definition_resolves_a_real_symbol_over_mcp() {
    if !rust_analyzer_available() {
        eprintln!("skipping: `rust-analyzer` not found on PATH");
        return;
    }
    let mut server = Server::start();

    let text = server.call_until("find_definition", server_type_use_site(), |text| {
        !text.contains("still starting")
    });

    // A use in main.rs resolves to the struct in another module, with its source.
    assert!(
        text.starts_with("src/mcp/server.rs:") && text.contains("pub struct GroundwireServer"),
        "expected the struct definition in src/mcp/server.rs, got: {text:?}"
    );
}

#[test]
fn find_references_lists_uses_across_files_over_mcp() {
    if !rust_analyzer_available() {
        eprintln!("skipping: `rust-analyzer` not found on PATH");
        return;
    }
    let mut server = Server::start();

    let text = server.call_until("find_references", server_type_use_site(), |text| {
        !text.contains("still starting")
    });

    let mut lines = text.lines();
    let heading = lines.next().unwrap_or_default();
    assert!(
        heading.ends_with("references:"),
        "unexpected heading: {heading:?}"
    );

    let references: Vec<&str> = lines.collect();
    assert!(
        references.iter().all(|line| is_location_in_this_repo(line)),
        "{references:?}"
    );
    // The type is used where it is constructed and where its methods are defined.
    assert!(
        references
            .iter()
            .any(|line| line.starts_with("src/main.rs:")),
        "{references:?}"
    );
    assert!(
        references
            .iter()
            .any(|line| line.starts_with("src/mcp/server.rs:")),
        "{references:?}"
    );
}

/// Process ids of the rust-analyzer started by the given groundwire process.
#[cfg(target_os = "linux")]
fn language_server_pids(groundwire: u32) -> Vec<u32> {
    let mut pids = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("read /proc").flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // "pid (comm) state ppid ...". The command name may itself contain spaces
        // or parentheses, so split at the last closing one.
        let Some((before, after)) = stat.rsplit_once(')') else {
            continue;
        };
        let parent = after
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse::<u32>().ok());
        if before.ends_with("(rust-analyzer") && parent == Some(groundwire) {
            pids.push(pid);
        }
    }
    pids
}

#[cfg(target_os = "linux")]
#[test]
fn a_killed_language_server_is_replaced_and_queries_work_again() {
    if !rust_analyzer_available() {
        eprintln!("skipping: `rust-analyzer` not found on PATH");
        return;
    }
    let mut server = Server::start();
    let groundwire = server.child.id();

    let before = server.call_until("find_definition", server_type_use_site(), |text| {
        is_location_in_this_repo(text)
    });

    let original = language_server_pids(groundwire);
    assert_eq!(
        original.len(),
        1,
        "expected one rust-analyzer, found {original:?}"
    );
    let killed = Command::new("kill")
        .args(["-9", &original[0].to_string()])
        .status()
        .expect("run kill");
    assert!(killed.success());

    // Calls may fail while the replacement loads. An agent would try again.
    let after = server.call_until("find_definition", server_type_use_site(), |text| {
        is_location_in_this_repo(text)
    });
    assert_eq!(after, before);

    let replacement = language_server_pids(groundwire);
    assert_eq!(
        replacement.len(),
        1,
        "expected one rust-analyzer, found {replacement:?}"
    );
    assert_ne!(
        replacement, original,
        "the same process cannot have answered"
    );
}
