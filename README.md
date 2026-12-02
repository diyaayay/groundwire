# groundwire

[![CI](https://github.com/diyaayay/groundwire/actions/workflows/ci.yml/badge.svg)](https://github.com/diyaayay/groundwire/actions/workflows/ci.yml)

An LSP to MCP bridge in async Rust. It lets a coding agent ask a real language
server where a symbol is defined and where it is used, instead of grepping for
its name.

Agents read code well but navigate it badly. "Where is this type defined?" has
an exact answer, the one an editor gives you, but an agent without that tool
falls back to text search, which also matches comments, strings and unrelated
symbols that share the name. Editors get the exact answer from a language
server that has parsed and type-checked the project. groundwire puts that
server behind an MCP tool.

```text
agent ──MCP (JSON-RPC/stdio)──►  groundwire  ──LSP (JSON-RPC/stdio)──►  rust-analyzer
```

## Status

Early. Two tools work end to end, against rust-analyzer only.

| Part | What it does |
| --- | --- |
| `lsp::transport` | `Content-Length` JSON-RPC framing over async byte streams |
| `lsp::client` | Request/response correlation, timeouts, replies to server requests |
| `lsp::lifecycle` | `initialize`, then wait until the server reports it is ready |
| `lsp::session` | Starts the server in the background, restarts it if it dies, hands out the connection |
| `lsp::documents` | Keeps the server's copy of a queried file in step with disk |
| `lsp::uri` | Paths to `file://` URIs and back |
| `mcp::server` | `rmcp` server over stdio with two tools, `find_definition` and `find_references`, and a cap on concurrent queries |

Not built yet:

- Other tools: hover, workspace symbols, diagnostics.
- Other language servers. `rust-analyzer` is hardcoded as the command, and the
  preferred readiness signal is a rust-analyzer extension.
- Measurements on a large workspace. The numbers below are from this repo only.
- Windows paths.

## Design

Both protocols are JSON-RPC over stdio, so the work is mostly lifecycle and
failure handling. These are the decisions that shape the code.

**One task owns the server's stdout.** Responses arrive out of order and are
mixed with notifications and requests from the server. A single reader task
routes each frame: a response goes to the `oneshot` registered under its id,
everything else goes to a channel. Callers only need `&self`, so concurrent
tool calls share one language server without a lock around the client.

**Readiness comes from the server, not a timer.** rust-analyzer loads and
indexes the workspace after it starts, and a query sent too early comes back
empty or wrong with no error. groundwire opts in to rust-analyzer's
`experimental/serverStatus` notification and waits for it to report
`quiescent`. If a server never sends a status, it falls back to waiting for the
`$/progress` pass titled "Indexing" to end. The only timer is a backstop for a
server that goes completely silent.

**The agent is never kept waiting on startup.** The MCP handshake is answered
at once while rust-analyzer loads in the background. A tool call that arrives
early waits up to 20 seconds, then returns a "still starting, try again" result
the agent can read and act on.

**A crashed server is replaced.** When rust-analyzer's connection closes,
groundwire starts a new one and callers wait or are told to try again, the same
as at first startup. Restarts back off from one second up to thirty. After five
failures in a row it stops and every call returns the last reason. A server
that dies within a minute of starting counts as a failure, so a crash loop ends
instead of running forever.

**A request always ends.** If the server exits, every request in flight fails
straight away. If the server is alive but stuck, the request times out (60
seconds by default) and is cancelled on the server. A tool call never hangs on
a dead language server.

**Load on the server is capped.** At most eight queries are with rust-analyzer
at once. Further calls wait in arrival order for up to ten seconds, then get a
"busy, try again" result. Queuing them here keeps the wait visible and bounded,
where inside the language server it would be neither.

**It stops cleanly.** When the agent disconnects, or on SIGINT or SIGTERM,
rust-analyzer gets the LSP `shutdown` and `exit` sequence and five seconds to
leave by itself before it is killed.

**Results are sized for an agent.** Each location comes with its line of
source, in the shape of a compiler or grep hit, so the agent does not need a
file read to see what it was pointed at. `find_references` reports the total
and lists at most fifty, sorted by file and position, so a widely used symbol
cannot flood the context.

**Failures are written for the agent.** A bad path, a server that is still
starting and a failed query all come back as tool results with a plain message,
not as protocol errors, because that is the text an agent actually gets to see.

**The server gets its replies.** rust-analyzer sends its own requests for the
whole session, for example before each progress report. They are answered in
the background after startup instead of being dropped.

**stdout is reserved for MCP.** The binary's stdout carries protocol frames, so
all logging goes to stderr through `tracing`.

## Try it

You need a recent Rust toolchain and `rust-analyzer` on your `PATH`.

### As an MCP server

```sh
cargo build
claude mcp add groundwire -- "$(pwd)/target/debug/groundwire"
```

groundwire serves its tools over stdio as soon as it starts, and loads
rust-analyzer on the current directory in the background. On a large project
the first calls may come back with "still starting" until the workspace has
loaded.

```text
find_definition { file_path: "src/main.rs", line: 43, character: 19 }
→ src/mcp/server.rs:119:12: pub struct GroundwireServer {
```

That call asks where `GroundwireServer`, used in `main.rs`, is defined, and
gets the struct definition in another module. Lines and columns are 1-based.

```text
find_references { file_path: "src/main.rs", line: 43, character: 19 }
→ 10 references:
  src/main.rs:14:22: use groundwire::mcp::GroundwireServer;
  src/main.rs:43:19: let service = GroundwireServer::new(session.clone(), root)
  src/mcp/mod.rs:5:17: pub use server::GroundwireServer;
  src/mcp/server.rs:125:6: impl GroundwireServer {
  ...
```

Pass `include_declaration: true` to list the declaration as well.

![groundwire's find_definition called from the MCP Inspector, resolving a symbol to its definition across files](docs/demo_mcp.png)

*The same call in the [MCP Inspector](https://github.com/modelcontextprotocol/inspector).
The screenshot is from an earlier commit, so its line numbers and output format
differ from the example above.*

### As examples

```sh
cargo run --example definition   # waits for readiness, resolves one definition
cargo run --example handshake    # the initialize handshake only
```

## Tests

```sh
cargo test
```

Most tests run the client against a scripted fake server over an in-memory
pipe. They cover out-of-order responses, a server that dies or stops answering
mid-request, replies to server requests, the readiness rules, document sync,
callers waiting on a server that is still starting, restarts after a crash,
the query cap, and shutdown.

Four end-to-end tests start the real binary and speak MCP to it: the tool
list, a definition, references across files, and a restart, where the test
kills rust-analyzer and checks that the same answer comes back from a new
process. They skip if rust-analyzer is not installed, and the restart test is
Linux only.

CI runs `cargo fmt --check`, `cargo clippy -D warnings` and the tests, with
rust-analyzer installed so the end-to-end tests run.

## Measurements

Measured on this repository (about 3,400 lines of Rust) with a release build,
rust-analyzer 1.100.0 and an Intel i5-1135G7 laptop. Three runs, 300 calls per
tool in each, timed from an MCP client over stdio. They say nothing yet about
a large workspace.

| What | Measured |
| --- | --- |
| MCP handshake answered | about 2 ms after launch |
| First successful answer, including rust-analyzer loading the workspace | 8.9 to 9.5 s |
| `find_definition`, median | 0.4 ms |
| `find_definition`, 95th percentile | 0.6 to 0.7 ms |
| `find_references`, median | 1.4 to 1.7 ms |
| `find_references`, 95th percentile | 2.0 to 2.2 ms |

The calls repeat one query, so rust-analyzer's caches are warm. The slowest
`find_references` call in each run, the first, took 180 to 270 ms.

## Layout

```text
src/
  lib.rs            crate docs
  main.rs           serve MCP over stdio, supervise rust-analyzer, stop on signals
  lsp/
    transport.rs    Content-Length framing
    client.rs       reader task, request correlation, timeouts, server requests
    lifecycle.rs    initialize and readiness
    session.rs      background startup, restart on crash, callers wait with a deadline
    documents.rs    didOpen once, didChange after
    uri.rs          file:// URIs
    testing.rs      fake server for tests
  mcp/
    server.rs       rmcp server, the two tools, the query cap
examples/
  handshake.rs
  definition.rs
tests/
  mcp_stdio.rs      end-to-end tests against rust-analyzer
```

## Built with

Rust (edition 2024), [tokio](https://tokio.rs),
[rmcp](https://crates.io/crates/rmcp), [serde](https://serde.rs) and
[tracing](https://crates.io/crates/tracing).

## License

MIT or Apache-2.0, at your option.
