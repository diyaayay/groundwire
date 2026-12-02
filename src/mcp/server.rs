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

use std::collections::HashMap;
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

/// Arguments for the `find_references` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FindReferencesParams {
    /// Path to the source file, relative to the workspace root.
    pub file_path: String,
    /// 1-based line number of the symbol to look up.
    pub line: u32,
    /// 1-based column of the symbol to look up.
    pub character: u32,
    /// Also list the symbol's own declaration. Defaults to false.
    #[serde(default)]
    pub include_declaration: bool,
}

/// Most references listed in one result. A widely used symbol can have thousands,
/// which would flood the agent's context. The total is always reported, so the
/// agent knows when it is looking at a part of the list.
const MAX_REFERENCES: usize = 50;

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
        description = "Find where the symbol at a file position is defined. Returns each definition as file:line:column followed by that line of source. Read-only.",
        annotations(read_only_hint = true)
    )]
    async fn find_definition(
        &self,
        Parameters(params): Parameters<FindDefinitionParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(tool_result(self.definition(&params).await))
    }

    #[tool(
        description = "Find every use of the symbol at a file position, across the workspace. Returns the total and each reference as file:line:column followed by that line of source. Read-only.",
        annotations(read_only_hint = true)
    )]
    async fn find_references(
        &self,
        Parameters(params): Parameters<FindReferencesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(tool_result(self.references(&params).await))
    }
}

/// Failures are returned as tool results marked as errors, not as protocol
/// errors. A client shows the agent the text of a tool result, so it can fix the
/// path, try again, or report why the language server is down. A protocol error
/// is usually shown as an opaque failure of the tool itself.
fn tool_result(outcome: Result<String, String>) -> CallToolResult {
    match outcome {
        Ok(answer) => CallToolResult::success(vec![ContentBlock::text(answer)]),
        Err(problem) => CallToolResult::error(vec![ContentBlock::text(problem)]),
    }
}

impl GroundwireServer {
    /// The answer to a `find_definition` call, or a message for the caller that
    /// says what went wrong.
    async fn definition(&self, params: &FindDefinitionParams) -> Result<String, String> {
        let result = self
            .query(
                "textDocument/definition",
                &params.file_path,
                params.line,
                params.character,
                json!({}),
            )
            .await?;

        let found = locations(&result);
        if found.is_empty() {
            return Ok("No definition found at that position.".to_owned());
        }

        let mut sources = SourceLines::default();
        let mut lines = Vec::with_capacity(found.len());
        for location in found {
            lines.push(render_location(&self.root, location, &mut sources).await);
        }
        Ok(lines.join("\n"))
    }

    /// The answer to a `find_references` call, or a message for the caller that
    /// says what went wrong.
    async fn references(&self, params: &FindReferencesParams) -> Result<String, String> {
        let result = self
            .query(
                "textDocument/references",
                &params.file_path,
                params.line,
                params.character,
                json!({ "context": { "includeDeclaration": params.include_declaration } }),
            )
            .await?;

        let mut found = locations(&result);
        if found.is_empty() {
            return Ok("No references found at that position.".to_owned());
        }
        // The server's order is not specified. Sorting by file and position makes
        // the list readable and makes the part kept by the cap the same every time.
        found.sort_by_key(|location| position_key(location));

        let mut sources = SourceLines::default();
        let mut lines = vec![references_heading(found.len())];
        for location in found.into_iter().take(MAX_REFERENCES) {
            lines.push(render_location(&self.root, location, &mut sources).await);
        }
        Ok(lines.join("\n"))
    }
}

/// File, then line, then column.
fn position_key(location: &Value) -> (&str, u64, u64) {
    let start = &location["range"]["start"];
    (
        location["uri"].as_str().unwrap_or(""),
        start["line"].as_u64().unwrap_or(0),
        start["character"].as_u64().unwrap_or(0),
    )
}

/// The first line of a `find_references` result: how many there are, and whether
/// the list below it is complete.
fn references_heading(total: usize) -> String {
    match total {
        1 => "1 reference:".to_owned(),
        n if n <= MAX_REFERENCES => format!("{n} references:"),
        n => format!("{n} references, showing the first {MAX_REFERENCES}:"),
    }
}

impl GroundwireServer {
    /// Send one query about a position in a file and return the raw result.
    ///
    /// Everything a position-based tool has to get right before it may ask is
    /// here, in order: the path is inside the workspace, the language server is
    /// up, a query slot is free, and the server has the file's current text.
    /// `extra` is merged into the request parameters.
    async fn query(
        &self,
        method: &str,
        file_path: &str,
        line: u32,
        character: u32,
        extra: Value,
    ) -> Result<Value, String> {
        let absolute = resolve_in_workspace(&self.root, file_path)?;
        let source = tokio::fs::read_to_string(&absolute)
            .await
            .map_err(|e| format!("cannot read {file_path}: {e}"))?;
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

        // The tools take 1-based coordinates; LSP positions are zero-based.
        let mut params = json!({
            "textDocument": { "uri": file_uri },
            "position": {
                "line": line.saturating_sub(1),
                "character": character.saturating_sub(1),
            }
        });
        if let (Some(params), Value::Object(extra)) = (params.as_object_mut(), extra) {
            params.extend(extra);
        }

        connection
            .client
            .request(method, params)
            .await
            .map_err(|e| format!("{method} failed: {e:#}"))
    }
}

/// Longest piece of a source line shown next to a location. A minified or
/// generated line would otherwise put kilobytes into a single result.
const MAX_SOURCE_CHARS: usize = 160;

/// The lines of files that locations point into, read at most once per result.
#[derive(Default)]
struct SourceLines {
    /// `None` records a file that could not be read, so it is not tried again.
    files: HashMap<PathBuf, Option<Vec<String>>>,
}

impl SourceLines {
    /// The trimmed text of a zero-based line, if the file can be read and the
    /// line has anything on it.
    async fn line(&mut self, path: &Path, index: usize) -> Option<String> {
        if !self.files.contains_key(path) {
            let lines = tokio::fs::read_to_string(path)
                .await
                .ok()
                .map(|text| text.lines().map(str::to_owned).collect());
            self.files.insert(path.to_owned(), lines);
        }

        let text = self.files.get(path)?.as_ref()?.get(index)?.trim();
        if text.is_empty() {
            return None;
        }
        Some(text.chars().take(MAX_SOURCE_CHARS).collect())
    }
}

/// Render an LSP `Location` as `path:line:col: source`, the shape of a compiler
/// or grep hit. The path is relative to the workspace root when it is inside it.
/// The source text saves the agent a file read just to see what it was pointed at.
/// It is left off when the file cannot be read.
async fn render_location(root: &Path, location: &Value, sources: &mut SourceLines) -> String {
    let location_uri = location["uri"].as_str().unwrap_or("<unknown>");
    let start = &location["range"]["start"];
    let line = start["line"].as_u64().unwrap_or(0);
    let column = start["character"].as_u64().unwrap_or(0);

    let Some(path) = uri::to_path(location_uri) else {
        return format!("{location_uri}:{}:{}", line + 1, column + 1);
    };
    let shown = path.strip_prefix(root).unwrap_or(&path).display();
    let position = format!("{shown}:{}:{}", line + 1, column + 1);

    let index = usize::try_from(line).unwrap_or(usize::MAX);
    match sources.line(&path, index).await {
        Some(text) => format!("{position}: {text}"),
        None => position,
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

/// The locations in a response, which is a single `Location`, an array of them,
/// or `null`.
fn locations(result: &Value) -> Vec<&Value> {
    match result {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) => vec![result],
        _ => Vec::new(),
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
             Use find_definition to resolve where a symbol is defined and \
             find_references to list where it is used, instead of grepping \
             for its name."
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

    use serde_json::{Value, json};

    use super::{
        MAX_REFERENCES, MAX_SOURCE_CHARS, QueryLimit, SourceLines, locations, position_key,
        references_heading, render_location, resolve_in_workspace,
    };
    use crate::lsp::uri;

    fn location(path: &std::path::Path, line: u64, character: u64) -> Value {
        json!({
            "uri": uri::from_path(path).unwrap(),
            "range": {
                "start": { "line": line, "character": character },
                "end": { "line": line, "character": character + 1 }
            }
        })
    }

    #[tokio::test]
    async fn location_is_rendered_with_its_line_of_source() {
        let fixture = Fixture::new("render");
        let file = fixture.root.join("src/lib.rs");
        fs::write(&file, "mod a;\n\n    pub fn two() {}\n").unwrap();

        let mut sources = SourceLines::default();
        let rendered = render_location(&fixture.root, &location(&file, 2, 11), &mut sources).await;
        assert_eq!(rendered, "src/lib.rs:3:12: pub fn two() {}");

        // A blank line has no text worth showing.
        let blank = render_location(&fixture.root, &location(&file, 1, 0), &mut sources).await;
        assert_eq!(blank, "src/lib.rs:2:1");
    }

    #[tokio::test]
    async fn location_outside_the_workspace_keeps_its_full_path() {
        let fixture = Fixture::new("render-outside");
        let file = fixture.base.join("outside/secret.rs");
        fs::write(&file, "struct Dependency;\n").unwrap();

        let mut sources = SourceLines::default();
        let rendered = render_location(&fixture.root, &location(&file, 0, 7), &mut sources).await;
        assert_eq!(
            rendered,
            format!("{}:1:8: struct Dependency;", file.display())
        );
    }

    #[tokio::test]
    async fn unreadable_file_and_long_line_degrade_gracefully() {
        let fixture = Fixture::new("render-degraded");
        let mut sources = SourceLines::default();

        let missing = fixture.root.join("src/gone.rs");
        let rendered =
            render_location(&fixture.root, &location(&missing, 4, 0), &mut sources).await;
        assert_eq!(rendered, "src/gone.rs:5:1");

        let long = fixture.root.join("src/lib.rs");
        fs::write(&long, "x".repeat(MAX_SOURCE_CHARS * 3)).unwrap();
        let rendered = render_location(&fixture.root, &location(&long, 0, 0), &mut sources).await;
        assert_eq!(
            rendered,
            format!("src/lib.rs:1:1: {}", "x".repeat(MAX_SOURCE_CHARS))
        );
    }

    #[test]
    fn references_heading_says_when_the_list_is_cut_short() {
        assert_eq!(references_heading(1), "1 reference:");
        assert_eq!(references_heading(7), "7 references:");
        assert_eq!(
            references_heading(MAX_REFERENCES),
            format!("{MAX_REFERENCES} references:")
        );
        assert_eq!(
            references_heading(MAX_REFERENCES + 1),
            format!(
                "{} references, showing the first {MAX_REFERENCES}:",
                MAX_REFERENCES + 1
            )
        );
    }

    #[test]
    fn references_sort_by_file_then_line_then_column() {
        let at = |file: &str, line: u64, character: u64| {
            json!({
                "uri": format!("file:///w/{file}"),
                "range": { "start": { "line": line, "character": character } }
            })
        };
        let mut found = vec![
            at("b.rs", 1, 0),
            at("a.rs", 9, 4),
            at("a.rs", 9, 2),
            at("a.rs", 2, 7),
        ];
        found.sort_by_key(|location| {
            let (file, line, column) = position_key(location);
            (file.to_owned(), line, column)
        });
        assert_eq!(
            found,
            [
                at("a.rs", 2, 7),
                at("a.rs", 9, 2),
                at("a.rs", 9, 4),
                at("b.rs", 1, 0)
            ]
        );
    }

    #[test]
    fn locations_accepts_every_shape_a_response_can_take() {
        let one = json!({ "uri": "file:///a.rs" });
        assert_eq!(locations(&one), vec![&one]);

        let many = json!([{ "uri": "file:///a.rs" }, { "uri": "file:///b.rs" }]);
        assert_eq!(locations(&many).len(), 2);

        assert!(locations(&Value::Null).is_empty());
        assert!(locations(&json!([])).is_empty());
    }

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
