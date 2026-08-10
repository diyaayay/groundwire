# groundwire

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
| `examples/definition` | End-to-end: wait for indexing, then resolve a real `textDocument/definition` | **done**, runs against real rust-analyzer |
| `mcp` | MCP server + the code-navigation tools | next |
| `format` | LSP results → compact, token-efficient text | planned |

The hard part is done: a language server is not ready the moment it starts —
rust-analyzer indexes the workspace first, and a query sent too early returns
wrong or empty results. groundwire detects readiness *for real*, by watching the
server's own `$/progress` stream for the indexing pass to finish — never a fixed
`sleep`. That's the foundation every tool builds on.

## Try it

Requires a recent Rust toolchain and `rust-analyzer` on your `PATH`.

```sh
# Waits for indexing, then asks "where is `write_message` defined?" — pointing at
# a call site in src/lsp/client.rs — and resolves it to the definition.
cargo run --example definition
```

```text
? asking: what is defined at src/lsp/client.rs:178:13
… initializing rust-analyzer and waiting for indexing (no fixed sleep) …
✓ server ready

→ `write_message` is defined at:
    src/lsp/transport.rs:26:14
```

That resolution is *semantic*: it jumps from a call site to the one true
definition, across files — something `grep` cannot do. There's also a smaller
proof-of-life that just completes the handshake and prints capabilities:

```sh
cargo run --example handshake   # initialize handshake only
cargo test                      # framing round-trip + boundary tests
cargo build                     # the whole crate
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
  main.rs           thin MCP-server entry point (stdio, tracing → stderr)
  lsp/
    mod.rs
    transport.rs    Content-Length framing (read_message / write_message)
    client.rs       the actor: request/response correlation + notification routing
    lifecycle.rs    initialize → ready state machine (indexing readiness via $/progress)
examples/
  handshake.rs      proof of life: the initialize handshake
  definition.rs     end-to-end: wait for indexing, resolve a real definition
```

## Built with

Rust (edition 2024) · [tokio](https://tokio.rs) ·
[rmcp](https://crates.io/crates/rmcp) · [serde](https://serde.rs) ·
[lsp-types](https://crates.io/crates/lsp-types) · [tracing](https://crates.io/crates/tracing)
