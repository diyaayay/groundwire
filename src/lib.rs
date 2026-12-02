//! # groundwire
//!
//! An LSP to MCP bridge. It speaks MCP to a coding agent, drives a real language
//! server over LSP, and answers navigation questions ("where is this defined?")
//! from the server's semantic model instead of a text search.
//!
//! ```text
//! agent ──MCP (JSON-RPC/stdio)──► groundwire ──LSP (JSON-RPC/stdio)──► rust-analyzer
//! ```
//!
//! - [`lsp`] is a hand-written async LSP client: framing, request/response
//!   correlation, and the startup sequence that decides when the server is ready.
//! - [`mcp`] is the `rmcp` server that exposes the tools.

pub mod lsp;
pub mod mcp;
