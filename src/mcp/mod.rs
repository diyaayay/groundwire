//! The MCP server side of the bridge: what the agent connects to. Built on `rmcp`.

pub mod server;

pub use server::GroundwireServer;
