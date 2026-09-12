//! The MCP server: exposes groundwire's capabilities as tools an agent can call.
//!
//! MCP and LSP are both JSON-RPC 2.0 over stdio, so this is the *mirror image* of
//! the `lsp` side: there we are a client driving rust-analyzer; here we are a
//! server answering Claude Code. The `rmcp` crate handles the protocol plumbing —
//! framing, `initialize`, `tools/list`, `tools/call` — and we just declare tools.
//!
//! How the `rmcp` macros fit together (worth understanding, since they generate a
//! lot of code on your behalf):
//!
//! - `#[tool]` marks an `async fn` as a tool. Its doc/`description` becomes the
//!   tool description the agent sees; its `Parameters<T>` argument becomes the
//!   tool's JSON input schema (derived from `T`'s `schemars::JsonSchema`).
//! - `#[tool_router]` on the inherent `impl` collects every `#[tool]` fn into a
//!   generated `Self::tool_router()`.
//! - `#[tool_handler]` on `impl ServerHandler` wires `tools/list` and `tools/call`
//!   to that router automatically — so we only hand-write `get_info`.
//!
//! This checkpoint stands the server up with **one tool whose body is a stub**.
//! Wiring it to the live LSP client is the next checkpoint — one new thing at a
//! time (the `rmcp` API here; the integration next).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;

/// Arguments for [`GroundwireServer::find_definition`].
///
/// `#[derive(schemars::JsonSchema)]` is what lets `#[tool]` publish an input schema
/// to the agent — the field docs below become the per-parameter descriptions it
/// reads. We use rmcp's re-exported `schemars` so its version can't drift from the
/// one rmcp generates against.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindDefinitionParams {
    /// Path to the source file, relative to the workspace root.
    pub file_path: String,
    /// 1-based line number of the symbol to resolve.
    pub line: u32,
    /// 1-based column of the symbol to resolve.
    pub character: u32,
}

/// The groundwire MCP server.
///
/// A unit struct for now — the next checkpoint gives it a warm LSP [`Client`] to
/// drive. It stays cheap to `Clone` because `rmcp` may clone the handler per
/// connection.
///
/// [`Client`]: crate::lsp::client::Client
#[derive(Clone, Default)]
pub struct GroundwireServer;

impl GroundwireServer {
    pub fn new() -> Self {
        Self
    }
}

#[tool_router]
impl GroundwireServer {
    /// Find where the symbol at a given file position is defined.
    ///
    /// `read_only_hint` tells the agent this tool never mutates the workspace —
    /// every groundwire tool is read-only, which is a deliberate part of the pitch.
    #[tool(
        description = "Find where the symbol at a file position is defined. Returns the definition's file:line:column. Read-only.",
        annotations(read_only_hint = true)
    )]
    async fn find_definition(
        &self,
        Parameters(params): Parameters<FindDefinitionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // STUB — not wired to rust-analyzer yet (next checkpoint). We echo the
        // request so we can prove the tool is reachable end-to-end from the agent.
        let message = format!(
            "find_definition is not wired to rust-analyzer yet.\n\
             received: {}:{}:{}",
            params.file_path, params.line, params.character
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]))
    }
}

#[tool_handler]
impl ServerHandler for GroundwireServer {
    /// Advertised at `initialize`. We declare the `tools` capability explicitly so
    /// clients know to call `tools/list`; `instructions` is a short hint the agent
    /// may use to decide when to reach for us.
    fn get_info(&self) -> ServerInfo {
        // `ServerInfo` is `#[non_exhaustive]`, so we can't use a struct literal even
        // with `..Default::default()` — we start from the default and set fields.
        let mut info = ServerInfo::default();
        info.server_info = Implementation::new("groundwire", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(
            "Semantic code navigation backed by a real language server. \
             Use find_definition to resolve where a symbol is defined, \
             instead of grepping for its name."
                .into(),
        );
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }
}
