//! The MCP server side of the bridge — what Claude Code connects to.
//!
//! Where [`lsp`](crate::lsp) makes us a *client* of rust-analyzer, this makes us a
//! *server* to the agent. Same protocol family (JSON-RPC 2.0 over stdio), opposite
//! role. Built on the `rmcp` crate.

pub mod server;

pub use server::GroundwireServer;
