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
//! ## Sharing the LSP client
//!
//! The server holds an [`Arc<Client>`]. That works *without a `Mutex`* because of a
//! decision made back in `client.rs`: `request`/`notify` take `&self` (the mutable
//! bits — stdin, the pending map — are behind the client's own internal locks). So
//! many concurrent `tools/call`s can share one client and one rust-analyzer safely,
//! each request correlated by id. The client's *`&mut self`* method
//! (`next_notification`) is only used once, during startup lifecycle, before we
//! wrap it in the `Arc` — so it never collides with the shared tool path.

use std::path::PathBuf;
use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::lsp::client::Client;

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

/// The groundwire MCP server: a warm, shared handle to a ready language server.
///
/// Cheap to `Clone` (an `Arc` bump + a `PathBuf`), which matters because `rmcp` may
/// clone the handler per connection.
#[derive(Clone)]
pub struct GroundwireServer {
    /// A rust-analyzer that has already finished indexing (see `main.rs`).
    client: Arc<Client>,
    /// The workspace root, for resolving relative paths and building `file://` URIs.
    root: PathBuf,
}

impl GroundwireServer {
    pub fn new(client: Arc<Client>, root: PathBuf) -> Self {
        Self { client, root }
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
        let absolute = self.root.join(&params.file_path);
        let source = std::fs::read_to_string(&absolute).map_err(|e| {
            ErrorData::invalid_params(format!("cannot read {}: {e}", params.file_path), None)
        })?;
        let file_uri = format!("file://{}", absolute.display());

        // Tell the server the file's current contents. Sending it every call keeps us
        // correct even if the on-disk file changed since indexing.
        self.client
            .notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": file_uri,
                        "languageId": "rust",
                        "version": 1,
                        "text": source,
                    }
                }),
            )
            .await
            .map_err(|e| ErrorData::internal_error(format!("didOpen failed: {e}"), None))?;

        // LSP positions are zero-based; our tool takes friendlier 1-based coordinates.
        let result = self
            .client
            .request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": file_uri },
                    "position": {
                        "line": params.line.saturating_sub(1),
                        "character": params.character.saturating_sub(1),
                    }
                }),
            )
            .await
            .map_err(|e| {
                ErrorData::internal_error(format!("definition query failed: {e}"), None)
            })?;

        let answer = match first_location(&result) {
            Some(location) => self.render_location(location),
            None => "No definition found at that position.".to_string(),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(answer)]))
    }
}

impl GroundwireServer {
    /// Render one LSP `Location` as a compact, agent-friendly `path:line:col`, with
    /// the path made relative to the workspace root when possible.
    fn render_location(&self, location: &Value) -> String {
        let uri = location["uri"].as_str().unwrap_or("<unknown>");
        let line = location["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
        let column = location["range"]["start"]["character"]
            .as_u64()
            .unwrap_or(0)
            + 1;

        let path = uri.strip_prefix("file://").unwrap_or(uri);
        let relative = self
            .root
            .to_str()
            .and_then(|root| path.strip_prefix(&format!("{root}/")))
            .unwrap_or(path);

        format!("{relative}:{line}:{column}")
    }
}

/// A definition response is either a single `Location` or an array of them (or
/// `null`). Return the first, whichever shape it took.
fn first_location(result: &Value) -> Option<&Value> {
    match result {
        Value::Array(items) => items.first(),
        Value::Object(_) => Some(result),
        _ => None,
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
