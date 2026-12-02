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
use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{ErrorData, ServerHandler, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;

use crate::lsp::session::Session;
use crate::lsp::uri;

/// How long a tool call waits for the language server to finish starting.
///
/// It has to stay well under the tool-call timeout of the agent on the other end.
/// Otherwise the agent gives up first and never sees the "still starting" answer
/// that tells it to try again.
const READY_WAIT: Duration = Duration::from_secs(20);

/// How many queries may be with the language server at once.
///
/// Past a handful in flight, extra queries only queue up inside the language
/// server, where they cannot be timed out one by one or reported on. Holding them
/// here keeps the wait visible and bounded. The number is a chosen default, not a
/// measured optimum.
const MAX_CONCURRENT_QUERIES: usize = 8;

/// How long a call waits for a free slot before it is turned away.
const QUEUE_WAIT: Duration = Duration::from_secs(10);

/// A cap on concurrent queries, with a bounded wait for a free slot.
#[derive(Clone)]
struct QueryLimit {
    slots: Arc<Semaphore>,
    max: usize,
    wait: Duration,
}

impl QueryLimit {
    fn new(max: usize, wait: Duration) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(max)),
            max,
            wait,
        }
    }

    /// Wait for a free slot. The slot is given back when the permit is dropped.
    /// Callers are served in the order they arrived.
    async fn enter(&self) -> Result<SemaphorePermit<'_>, String> {
        match timeout(self.wait, self.slots.acquire()).await {
            Ok(Ok(permit)) => Ok(permit),
            // The semaphore is never closed, so this is not expected to happen.
            Ok(Err(_closed)) => Err("groundwire is not accepting queries".to_owned()),
            Err(_elapsed) => Err(format!(
                "groundwire is busy: {} queries are already running and no slot came free \
                 within {:?}; try again shortly",
                self.max, self.wait
            )),
        }
    }
}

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
    limit: QueryLimit,
    root: PathBuf,
}

impl GroundwireServer {
    pub fn new(session: Session, root: PathBuf) -> Self {
        Self {
            session,
            limit: QueryLimit::new(MAX_CONCURRENT_QUERIES, QUEUE_WAIT),
            root,
        }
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
        let source = tokio::fs::read_to_string(&absolute)
            .await
            .map_err(|e| format!("cannot read {}: {e}", params.file_path))?;
        let file_uri = uri::from_path(&absolute).map_err(|e| format!("{e:#}"))?;

        let connection = self
            .session
            .connection(READY_WAIT)
            .await
            .map_err(|not_ready| not_ready.to_string())?;

        // Taken after the connection is ready, so the cap measures load on the
        // language server and not callers waiting for it to start.
        let _slot = self.limit.enter().await?;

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

    use std::time::Duration;

    use super::{QueryLimit, resolve_in_workspace};

    #[tokio::test]
    async fn calls_beyond_the_limit_wait_and_are_then_turned_away() {
        let limit = QueryLimit::new(2, Duration::from_millis(50));

        let first = limit.enter().await.unwrap();
        let _second = limit.enter().await.unwrap();

        let refused = limit.enter().await.unwrap_err();
        assert!(
            refused.contains("busy: 2 queries are already running"),
            "{refused}"
        );
        assert!(refused.contains("try again"), "{refused}");

        // A finished call frees its slot for the next one.
        drop(first);
        assert!(limit.enter().await.is_ok());
    }

    #[tokio::test]
    async fn waiting_call_gets_the_slot_as_soon_as_one_is_free() {
        let limit = QueryLimit::new(1, Duration::from_secs(5));
        let held = limit.enter().await.unwrap();

        let waiting = tokio::spawn({
            let limit = limit.clone();
            async move { limit.enter().await.map(|_slot| ()) }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "got a slot while none was free");

        drop(held);
        assert_eq!(waiting.await.unwrap(), Ok(()));
    }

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
