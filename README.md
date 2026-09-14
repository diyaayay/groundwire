# groundwire

[![CI](https://github.com/diyaayay/groundwire/actions/workflows/ci.yml/badge.svg)](https://github.com/diyaayay/groundwire/actions/workflows/ci.yml)

A correctness-first, token-efficient **LSP → MCP bridge**, written in async Rust.

Coding agents read code well but *navigate* it poorly. Questions like "who calls
this function?", "where is this type defined?", and "what does this expression
resolve to?" have exact answers — the ones your editor gives you instantly — yet
an agent without those tools falls back to `grep`, which happily returns
comments, string literals, and unrelated symbols that merely share a name.

Editors don't guess. They ask a **Language Server** (rust-analyzer, tsserver,
gopls, …) that has actually parsed and type-checked the project. `groundwire` is
the adapter that puts that same semantic layer in front of an agent: it speaks
**MCP** to the agent, drives a real language server over **LSP**, and returns
compact, LLM-shaped answers instead of raw editor payloads.

```text
Claude Code ──MCP (JSON-RPC/stdio)──►  groundwire  ──LSP (JSON-RPC/stdio)──►  rust-analyzer
            ◄──── compact snippets ───            ◄──── Location / Hover ────
```

Both protocols are JSON-RPC 2.0 over stdio, so the bridge is fundamentally a
translation and *lifecycle* problem — not a networking one.

## Status

Early and built in the open. This is a from-scratch implementation; each layer
lands only once it works against a real language server, not as an empty stub.

| Layer | What it does | State |
| --- | --- | --- |
| `lsp::transport` | `Content-Length` JSON-RPC framing over async byte streams | **done**, unit-tested |
| `lsp::client` | Request/response correlation + notification routing (the actor task) | **done** |
| `lsp::lifecycle` | `initialize → ready` state machine, indexing-readiness detection | **done** |
| `mcp` server | `rmcp` server over stdio exposing `find_definition`, wired to live rust-analyzer | **done**, usable in Claude Code |
| more tools | `find_references`, `hover`, workspace symbols, diagnostics | next |
| `format` | LSP results → compact, token-efficient text | planned |

**It runs end-to-end today:** an agent can connect over MCP and call
`find_definition`, and groundwire answers it by driving real rust-analyzer.

The reason that works — and the part most bridges get wrong — is readiness. A
language server is not ready the moment it starts: rust-analyzer indexes the
workspace first, and a query sent too early returns wrong or empty results.
groundwire detects readiness *for real*, by watching the server's own
`$/progress` stream for the indexing pass to finish — never a fixed `sleep`.

## Try it

Requires a recent Rust toolchain and `rust-analyzer` on your `PATH`.

### As an MCP server (what an agent actually uses)

```sh
cargo build
claude mcp add groundwire -- "$(pwd)/target/debug/groundwire"
```

On startup groundwire spawns rust-analyzer, waits for it to finish indexing, and
serves a `find_definition` tool over stdio. Ask your agent where a symbol is
defined and it resolves through the real language server:

```text
find_definition { file_path: "src/main.rs", line: 62, character: 19 }
→ src/mcp/server.rs:61:12
```

That is "where is `GroundwireServer` — used here in `main.rs` — actually
defined?" answered with its definition, *across modules*. It's semantic: a jump
from a use site to the one true definition, which `grep` cannot do.

![groundwire's find_definition called from the MCP Inspector, resolving a symbol to its definition across files](docs/demo_mcp.png)

*Verified with the [MCP Inspector](https://github.com/modelcontextprotocol/inspector): groundwire connected as an MCP server (left), the `find_definition` call and its `src/mcp/server.rs:61:12` result (center).*

### As standalone examples (no agent needed)

```sh
cargo run --example definition   # waits for indexing, resolves a real definition
cargo run --example handshake    # the initialize handshake only
cargo test                       # framing round-trip + boundary tests
```

## Design principles

- **Correctness before features.** A fast wrong answer is worse than a slow
  right one. Readiness is detected from the server's own progress signals, never
  guessed with a timer.
- **stdout is sacred.** On the binary, stdout carries the MCP protocol stream.
  Every human-facing log line goes to stderr via `tracing`; nothing else is
  allowed to touch stdout.
- **Token-efficient output.** Editor payloads are verbose. The agent gets the
  minimal snippet that answers the question, not a raw `Location` array.
- **Library + thin binary.** All logic lives in the `groundwire` library crate
  so it can be integration-tested against a real language server; the binary is
  just a stdio entry point.

## Layout

```text
src/
  lib.rs            crate docs + module map
  main.rs           entry point: bring rust-analyzer up, then serve MCP over stdio
  lsp/
    mod.rs
    transport.rs    Content-Length framing (read_message / write_message)
    client.rs       the actor: request/response correlation + notification routing
    lifecycle.rs    initialize → ready state machine (indexing readiness via $/progress)
  mcp/
    mod.rs
    server.rs       rmcp server + the find_definition tool
examples/
  handshake.rs      proof of life: the initialize handshake
  definition.rs     end-to-end: wait for indexing, resolve a real definition
```

## Built with

Rust (edition 2024) · [tokio](https://tokio.rs) ·
[rmcp](https://crates.io/crates/rmcp) · [serde](https://serde.rs) ·
[lsp-types](https://crates.io/crates/lsp-types) · [tracing](https://crates.io/crates/tracing)
