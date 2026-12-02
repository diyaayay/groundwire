//! The MCP server: exposes groundwire's capabilities as tools an agent can call.
//!
//! `rmcp` handles the protocol (framing, `initialize`, `tools/list`, `tools/call`)
//! and the macros below generate the routing, so this file only declares tools.
//!
//! The server answers the MCP handshake before the language server is ready. Each
//! tool call asks the [`Session`] for the connection and waits a bounded time for
//! it.
//!
//! Tool calls share one connection with no mutex around it. That is sound because
//! `Client::request` and `Client::notify` take `&self`, so concurrent calls share
//! one language server and are told apart by request id.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::lsp::session::Session;
use crate::lsp::uri;

/// How long a tool call waits for the language server to finish starting.
///
/// It has to stay well under the tool-call timeout of the agent on the other end.
/// Otherwise the agent gives up first and never sees the "still starting" answer
/// that tells it to try again.
const READY_WAIT: Duration = Duration::from_secs(20);

/// Arguments for the `find_definition` tool.
///
/// The field docs are published to the agent as parameter descriptions. `schemars`
/// is rmcp's re-export so its version cannot drift from the one rmcp expects.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindDefinitionParams {
    /// Path to the source file, relative to the workspace root.
    pub file_path: String,
    /// 1-based line number of the symbol to resolve.
    pub line: u32,
    /// 1-based column of the symbol to resolve.
    pub character: u32,
}

/// The groundwire MCP server: a shared handle to a language server that may
/// still be starting.
///
/// Cheap to clone, which matters because `rmcp` may clone the handler.
#[derive(Clone)]
pub struct GroundwireServer {
    session: Session,
    root: PathBuf,
}

impl GroundwireServer {
    pub fn new(session: Session, root: PathBuf) -> Self {
        Self { session, root }
    }
}

#[tool_router]
impl GroundwireServer {
    #[tool(
        description = "Find where the symbol at a file position is defined. Returns the definition's file:line:column. Read-only.",
        annotations(read_only_hint = true)
    )]
    async fn find_definition(
        &self,
        Parameters(params): Parameters<FindDefinitionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        // Failures are returned as tool results marked as errors, not as protocol
        // errors. A client shows the agent the text of a tool result, so it can
        // fix the path, try again, or report why the language server is down. A
        // protocol error is usually shown as an opaque failure of the tool itself.
        let result = match self.definition(&params).await {
            Ok(answer) => CallToolResult::success(vec![ContentBlock::text(answer)]),
            Err(problem) => CallToolResult::error(vec![ContentBlock::text(problem)]),
        };
        Ok(result)
    }
}

impl GroundwireServer {
    /// The answer to a `find_definition` call, or a message for the caller that
    /// says what went wrong.
    async fn definition(&self, params: &FindDefinitionParams) -> Result<String, String> {
        let absolute = resolve_in_workspace(&self.root, &params.file_path)?;
        let source = std::fs::read_to_string(&absolute)
            .map_err(|e| format!("cannot read {}: {e}", params.file_path))?;
        let file_uri = uri::from_path(&absolute).map_err(|e| format!("{e:#}"))?;

        let connection = self
            .session
            .connection(READY_WAIT)
            .await
            .map_err(|not_ready| not_ready.to_string())?;

        // The file may have been edited since it was indexed or last queried.
        connection
            .documents
            .sync(&connection.client, &file_uri, &source)
            .await
            .map_err(|e| format!("could not send the file to the language server: {e:#}"))?;

        // The tool takes 1-based coordinates; LSP positions are zero-based.
        let result = connection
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
            .map_err(|e| format!("definition query failed: {e:#}"))?;

        Ok(match first_location(&result) {
            Some(location) => self.render_location(location),
            None => "No definition found at that position.".to_string(),
        })
    }

    /// Render an LSP `Location` as `path:line:col`, relative to the workspace root
    /// when the path is inside it.
    fn render_location(&self, location: &Value) -> String {
        let location_uri = location["uri"].as_str().unwrap_or("<unknown>");
        let line = location["range"]["start"]["line"].as_u64().unwrap_or(0) + 1;
        let column = location["range"]["start"]["character"]
            .as_u64()
            .unwrap_or(0)
            + 1;

        let shown = match uri::to_path(location_uri) {
            Some(path) => path
                .strip_prefix(&self.root)
                .unwrap_or(&path)
                .display()
                .to_string(),
            None => location_uri.to_string(),
        };

        format!("{shown}:{line}:{column}")
    }
}

/// Resolve a tool's `file_path` to a file under the workspace root.
///
/// The caller is an agent, and the file is read and its text sent to the language
/// server, so the path is not trusted. The check is made on the canonical path,
/// which means neither `..` nor a symlink can reach a file outside the workspace.
fn resolve_in_workspace(root: &Path, file_path: &str) -> Result<PathBuf, String> {
    let canonical_root = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve the workspace root {}: {e}", root.display()))?;
    let canonical = root
        .join(file_path)
        .canonicalize()
        .map_err(|e| format!("cannot read {file_path}: {e}"))?;
    let relative = canonical
        .strip_prefix(&canonical_root)
        .map_err(|_| format!("{file_path} is outside the workspace"))?;

    // Rebuilt on the root as given, so the URI agrees with the one the language
    // server was started with even when the root itself is behind a symlink.
    Ok(root.join(relative))
}

/// A definition response is a single `Location`, an array of them, or `null`.
fn first_location(result: &Value) -> Option<&Value> {
    match result {
        Value::Array(items) => items.first(),
        Value::Object(_) => Some(result),
        _ => None,
    }
}

#[tool_handler]
impl ServerHandler for GroundwireServer {
    fn get_info(&self) -> ServerInfo {
        // `ServerInfo` is `#[non_exhaustive]`, so a struct literal is not allowed.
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::resolve_in_workspace;

    /// A scratch directory holding `workspace/src/lib.rs` and, next to the
    /// workspace, `outside/secret.rs`. Removed on drop.
    struct Fixture {
        base: PathBuf,
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            // The temp dir can sit behind a symlink. Resolving it first lets the
            // tests compare against plain joined paths.
            let base = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("groundwire-{}-{name}", std::process::id()));
            let root = base.join("workspace");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::create_dir_all(base.join("outside")).unwrap();
            fs::write(root.join("src/lib.rs"), "").unwrap();
            fs::write(base.join("outside/secret.rs"), "").unwrap();
            Self { base, root }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn relative_path_inside_the_workspace_resolves() {
        let fixture = Fixture::new("inside");
        assert_eq!(
            resolve_in_workspace(&fixture.root, "src/lib.rs"),
            Ok(fixture.root.join("src/lib.rs"))
        );
    }

    #[test]
    fn dot_dot_that_stays_inside_is_normalized() {
        let fixture = Fixture::new("normalized");
        assert_eq!(
            resolve_in_workspace(&fixture.root, "src/../src/lib.rs"),
            Ok(fixture.root.join("src/lib.rs"))
        );
    }

    #[test]
    fn absolute_path_inside_the_workspace_resolves() {
        let fixture = Fixture::new("absolute-inside");
        let absolute = fixture.root.join("src/lib.rs");
        assert_eq!(
            resolve_in_workspace(&fixture.root, absolute.to_str().unwrap()),
            Ok(absolute)
        );
    }

    #[test]
    fn dot_dot_out_of_the_workspace_is_rejected() {
        let fixture = Fixture::new("escape");
        let error = resolve_in_workspace(&fixture.root, "../outside/secret.rs").unwrap_err();
        assert!(error.contains("outside the workspace"), "{error}");
    }

    #[test]
    fn absolute_path_outside_the_workspace_is_rejected() {
        let fixture = Fixture::new("absolute-outside");
        let outside = fixture.base.join("outside/secret.rs");
        let error = resolve_in_workspace(&fixture.root, outside.to_str().unwrap()).unwrap_err();
        assert!(error.contains("outside the workspace"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_out_of_the_workspace_is_rejected() {
        let fixture = Fixture::new("symlink");
        std::os::unix::fs::symlink(
            fixture.base.join("outside/secret.rs"),
            fixture.root.join("src/link.rs"),
        )
        .unwrap();

        let error = resolve_in_workspace(&fixture.root, "src/link.rs").unwrap_err();
        assert!(error.contains("outside the workspace"), "{error}");
    }

    #[test]
    fn missing_file_reports_the_path_it_was_given() {
        let fixture = Fixture::new("missing");
        let error = resolve_in_workspace(&fixture.root, "src/nope.rs").unwrap_err();
        assert!(error.contains("cannot read src/nope.rs"), "{error}");
    }
}
