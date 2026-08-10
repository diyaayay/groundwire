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
| `examples/handshake` | Spawn rust-analyzer, complete the `initialize` handshake, print its capabilities | **done**, runs against real rust-analyzer |
| `lsp::client` | Request/response correlation + notification routing (the actor task) | next |
| `lsp::lifecycle` | `initialize → ready` state machine, indexing-readiness detection | next |
| `mcp` | MCP server + the code-navigation tools | planned |
| `format` | LSP results → compact, token-efficient text | planned |

The interesting problem lives in the two "next" rows. A language server is not
ready the moment it starts — rust-analyzer indexes the workspace first, and a
query sent too early returns wrong or empty results. Detecting readiness *for
real* (via the server's own `$/progress` signals, not a fixed `sleep`) is the
part that makes the answers trustworthy.

## Try the handshake

Requires a recent Rust toolchain and `rust-analyzer` on your `PATH`.

```sh
# Runs rust-analyzer against this very crate and prints the initialize result.
cargo run --example handshake
```

You should see rust-analyzer's advertised capabilities as pretty-printed JSON —
`definitionProvider`, `referencesProvider`, `hoverProvider`, and friends. Those
are the capabilities the later tools are built on.

```sh
cargo test     # framing round-trip + boundary tests
cargo build    # the whole crate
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
examples/
  handshake.rs      Phase-1 proof of life against real rust-analyzer
```

## Built with

Rust (edition 2024) · [tokio](https://tokio.rs) ·
[rmcp](https://crates.io/crates/rmcp) · [serde](https://serde.rs) ·
[lsp-types](https://crates.io/crates/lsp-types) · [tracing](https://crates.io/crates/tracing)
