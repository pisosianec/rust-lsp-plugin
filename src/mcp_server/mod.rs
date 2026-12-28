//! MCP server runtime scaffolding built on `rmcp`.

mod cargo_settings;
mod error;
mod identity;
mod registry;
mod schema;

use crate::lsp_client::session::HostShutdown;
use crate::lsp_client::workspace::CargoSettings;
use crate::lsp_client::{WorkspaceSession, WorkspaceSessionBuilder, WorkspaceSessionError};
use lsp_types::{
    CreateFile, DeleteFile, DocumentChangeOperation, DocumentChanges, GotoDefinitionResponse,
    HoverContents, MarkedString, MarkupKind, OneOf, Position, Range, RenameFile, ResourceOp,
    SymbolInformation, SymbolKind, TextEdit, Uri, WorkspaceEdit, WorkspaceLocation,
    WorkspaceSymbol, WorkspaceSymbolResponse,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolRequestParam, CallToolResult, ListToolsResult, PaginatedRequestParam, ProtocolVersion,
    ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::transport::{IntoTransport, stdio};
use rmcp::{ErrorData, Json, RoleServer, ServerHandler, ServiceExt};
use rmcp_macros::{tool, tool_router};
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub use error::{ServerError, ServerErrorKind};
use registry::Operation;
pub use registry::ServerState;
pub use schema::*;

/// Fallible result used by the MCP server runtime.
pub type ServerResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

const DEFAULT_WORKSPACE_READY_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_WORKSPACE_LOADING_TIMEOUT: Duration = Duration::from_secs(60);
const LOADING_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const RELOAD_WORKSPACE: &str = "reload_workspace";

/// Configuration used to create per-workspace rust-analyzer sessions on demand.
#[derive(Clone, PartialEq, Eq)]
pub struct WorkspaceSessionConfig {
    program: OsString,
    args: Vec<OsString>,
    envs: BTreeMap<OsString, OsString>,
    access_context: OsString,
    request_timeout: Option<Duration>,
    ready_timeout: Duration,
    workspace_loading_timeout: Duration,
}

impl std::fmt::Debug for WorkspaceSessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceSessionConfig")
            .field("request_timeout", &self.request_timeout)
            .field("ready_timeout", &self.ready_timeout)
            .field("workspace_loading_timeout", &self.workspace_loading_timeout)
            .finish_non_exhaustive()
    }
}

impl WorkspaceSessionConfig {
    /// Creates a new workspace session configuration for the given program.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            envs: BTreeMap::new(),
            access_context: OsString::new(),
            request_timeout: None,
            ready_timeout: DEFAULT_WORKSPACE_READY_TIMEOUT,
            workspace_loading_timeout: DEFAULT_WORKSPACE_LOADING_TIMEOUT,
        }
    }

    /// Adds a single command-line argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    /// Adds multiple command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_os_string()));
        self
    }

    /// Adds an environment variable for spawned workspace sessions.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .insert(identity::env_key(key.as_ref()), value.as_ref().to_owned());
        self
    }

    /// Partition this server's sessions when the trusted host changes access policy.
    /// Never derive this value from an MCP tool argument.
    pub fn access_context(mut self, context: impl AsRef<OsStr>) -> Self {
        self.access_context = context.as_ref().to_owned();
        self
    }

    /// Sets the request timeout used by created sessions.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Sets the ready timeout used during initialization.
    pub fn ready_timeout(mut self, timeout: Duration) -> Self {
        self.ready_timeout = timeout;
        self
    }

    /// Sets the MCP admission and explicit refresh timeout (default 60 seconds).
    /// A saved workspace may keep loading for up to three such intervals.
    pub fn workspace_loading_timeout(mut self, timeout: Duration) -> Self {
        self.workspace_loading_timeout = timeout;
        self
    }

    fn spawn_initialized(
        &self,
        program: &Path,
        workspace_root: &Path,
        settings: CargoSettings,
        shutdown: Option<HostShutdown>,
    ) -> Result<WorkspaceSession, WorkspaceSessionError> {
        let mut builder = WorkspaceSessionBuilder::new(program, workspace_root)
            .args(&self.args)
            .current_dir(workspace_root)
            .ready_timeout(self.ready_timeout)
            .cargo_settings(settings);

        if let Some(request_timeout) = self.request_timeout {
            builder = builder.request_timeout(request_timeout);
        }

        for (key, value) in &self.envs {
            builder = builder.env(key, value);
        }

        if shutdown
            .as_ref()
            .is_some_and(|host| host.token().is_cancelled())
        {
            return Err(crate::lsp_client::SessionError::Disconnected.into());
        }
        let mut session = builder.spawn_for_host(shutdown)?;
        let timeout = self.request_timeout.unwrap_or(DEFAULT_INITIALIZE_TIMEOUT);
        session.initialize_with_timeout(Some(timeout))?;
        Ok(session)
    }
}

/// An MCP handler for exactly one connection. Create a new handler per transport.
#[derive(Debug)]
pub struct RustAnalyzerMcpServer {
    state: Arc<ServerState>,
    tool_router: ToolRouter<Self>,
}

// Request tasks can outlive the transport and still own references to the handler.
struct ConnectionGuard(Arc<ServerState>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.disconnect();
    }
}

impl Default for RustAnalyzerMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl RustAnalyzerMcpServer {
    /// Creates a server with empty runtime state and an extendable tool router.
    pub fn new() -> Self {
        Self {
            state: Arc::new(ServerState::default()),
            tool_router: Self::tool_router(),
        }
    }

    /// Bind the entire registry to a trusted host's one-way shutdown signal.
    /// The process supervisor owns the hard deadline for blocking I/O.
    pub fn with_shutdown(shutdown: CancellationToken) -> Self {
        Self::for_host(HostShutdown::Daemon(shutdown))
    }

    fn for_host(shutdown: HostShutdown) -> Self {
        Self {
            state: Arc::new(ServerState::with_shutdown(shutdown)),
            tool_router: Self::tool_router(),
        }
    }

    /// Attach another independent connection to the same trusted host registry.
    pub fn new_client(&self) -> Self {
        Self {
            state: Arc::new(self.state.new_client()),
            tool_router: self.tool_router.clone(),
        }
    }

    /// Returns this connection's state. Copies refer to the same client.
    pub fn state(&self) -> Arc<ServerState> {
        Arc::clone(&self.state)
    }

    async fn read_workspace<T, F>(
        &self,
        root: PathBuf,
        operation: &'static str,
        f: F,
    ) -> Result<T, ErrorData>
    where
        T: Send + 'static,
        F: FnOnce(&WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        self.state
            .read(root, f)
            .await
            .map_err(|error| error.with_operation(operation).into())
    }

    async fn with_workspace_session_blocking<T, F>(
        &self,
        root: PathBuf,
        operation: impl Into<Operation>,
        f: F,
    ) -> Result<T, ErrorData>
    where
        T: Send + 'static,
        F: FnOnce(&mut WorkspaceSession) -> Result<T, WorkspaceSessionError> + Send + 'static,
    {
        self.state
            .run_async(root, operation.into(), f)
            .await
            .map_err(ErrorData::from)
    }

    /// Serve a single-client host and stop background launches when stdio closes.
    pub async fn serve_standalone(config: WorkspaceSessionConfig) -> ServerResult<()> {
        let stop = CancellationToken::new();
        let server = Self::for_host(HostShutdown::Standalone(stop.clone()));
        let _shutdown = stop.drop_guard();
        server.state.set_workspace_session_config(config);
        server.serve_stdio().await
    }

    /// Starts serving MCP traffic over stdio and waits until the transport closes.
    pub async fn serve_stdio(self) -> ServerResult<()> {
        self.serve_connection(stdio()).await
    }

    /// Serve a single transport and detach even if the serving future is cancelled.
    pub async fn serve_connection<T, E, A>(self, transport: T) -> ServerResult<()>
    where
        T: IntoTransport<RoleServer, E, A>,
        E: Error + Send + Sync + 'static,
    {
        let _connection = ConnectionGuard(self.state());
        let shutdown = self.state.shutdown();
        let serve = async move {
            self.serve(transport).await?.waiting().await?;
            Ok(())
        };
        let Some(shutdown) = shutdown else {
            return serve.await;
        };
        // Dropping rmcp's running service cancels only this connection and
        // its request contexts. The host token never belongs to a transport.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => Ok(()),
            result = serve => result,
        }
    }
}

fn normalize_workspace_root(root: &Path) -> Result<PathBuf, ServerError> {
    if !root.is_absolute() {
        return Err(ServerError::invalid_input(
            "workspace root must be an absolute path",
        ));
    }

    let normalized = std::fs::canonicalize(root).map_err(|_| {
        ServerError::invalid_input(format!(
            "workspace root is not available on disk: {}",
            root.display()
        ))
    })?;

    if !normalized.is_dir() {
        return Err(ServerError::invalid_input(format!(
            "workspace root must point to a directory: {}",
            normalized.display()
        )));
    }

    Ok(normalized)
}

// The daemon's working directory belongs to the first launcher. Never use
// it to interpret another connection's document path.
fn checked_document_path(path: PathBuf) -> Result<PathBuf, ServerError> {
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(ServerError::invalid_input(
            "document path must be an absolute path without NUL characters",
        ));
    }
    Ok(path)
}

fn to_lsp_position(position: TextPosition) -> Position {
    Position::new(position.line, position.character)
}

fn normalize_hover(hover: lsp_types::Hover) -> HoverSummary {
    HoverSummary {
        contents: normalize_hover_contents(hover.contents),
        range: hover.range.map(normalize_range),
    }
}

fn normalize_hover_contents(contents: HoverContents) -> HoverContent {
    match contents {
        HoverContents::Scalar(marked) => HoverContent::Markdown(normalize_marked_string(marked)),
        HoverContents::Array(items) => HoverContent::Markdown(
            items
                .into_iter()
                .map(normalize_marked_string)
                .collect::<Vec<_>>()
                .join("\n\n"),
        ),
        HoverContents::Markup(markup) => {
            if markup.kind == MarkupKind::PlainText {
                HoverContent::PlainText(markup.value)
            } else {
                HoverContent::Markdown(markup.value)
            }
        }
    }
}

fn normalize_marked_string(value: MarkedString) -> String {
    match value {
        MarkedString::String(text) => text,
        MarkedString::LanguageString(language) => {
            format!("```{}\n{}\n```", language.language, language.value)
        }
    }
}

fn normalize_definitions(definitions: Option<GotoDefinitionResponse>) -> Vec<DocumentLocation> {
    match definitions {
        None => Vec::new(),
        Some(GotoDefinitionResponse::Scalar(location)) => vec![normalize_location(location)],
        Some(GotoDefinitionResponse::Array(locations)) => {
            locations.into_iter().map(normalize_location).collect()
        }
        Some(GotoDefinitionResponse::Link(links)) => links
            .into_iter()
            .map(|link| DocumentLocation {
                document_path: uri_to_path(&link.target_uri),
                range: normalize_range(link.target_selection_range),
            })
            .collect(),
    }
}

fn normalize_workspace_symbols(symbols: Option<WorkspaceSymbolResponse>) -> Vec<SymbolSummary> {
    match symbols {
        None => Vec::new(),
        Some(WorkspaceSymbolResponse::Flat(symbols)) => {
            symbols.into_iter().map(normalize_flat_symbol).collect()
        }
        Some(WorkspaceSymbolResponse::Nested(symbols)) => {
            symbols.into_iter().map(normalize_nested_symbol).collect()
        }
    }
}

fn normalize_flat_symbol(symbol: SymbolInformation) -> SymbolSummary {
    SymbolSummary {
        name: symbol.name,
        kind: symbol_kind_name(symbol.kind),
        container_name: symbol.container_name,
        location: normalize_location(symbol.location),
    }
}

fn normalize_nested_symbol(symbol: WorkspaceSymbol) -> SymbolSummary {
    let location = match symbol.location {
        OneOf::Left(location) => normalize_location(location),
        OneOf::Right(WorkspaceLocation { uri }) => DocumentLocation {
            document_path: uri_to_path(&uri),
            range: TextRange {
                start: TextPosition {
                    line: 0,
                    character: 0,
                },
                end: TextPosition {
                    line: 0,
                    character: 0,
                },
            },
        },
    };

    SymbolSummary {
        name: symbol.name,
        kind: symbol_kind_name(symbol.kind),
        container_name: symbol.container_name,
        location,
    }
}

fn symbol_kind_name(kind: SymbolKind) -> String {
    if kind == SymbolKind::FILE {
        "file".to_owned()
    } else if kind == SymbolKind::MODULE {
        "module".to_owned()
    } else if kind == SymbolKind::NAMESPACE {
        "namespace".to_owned()
    } else if kind == SymbolKind::PACKAGE {
        "package".to_owned()
    } else if kind == SymbolKind::CLASS {
        "class".to_owned()
    } else if kind == SymbolKind::METHOD {
        "method".to_owned()
    } else if kind == SymbolKind::PROPERTY {
        "property".to_owned()
    } else if kind == SymbolKind::FIELD {
        "field".to_owned()
    } else if kind == SymbolKind::CONSTRUCTOR {
        "constructor".to_owned()
    } else if kind == SymbolKind::ENUM {
        "enum".to_owned()
    } else if kind == SymbolKind::INTERFACE {
        "interface".to_owned()
    } else if kind == SymbolKind::FUNCTION {
        "function".to_owned()
    } else if kind == SymbolKind::VARIABLE {
        "variable".to_owned()
    } else if kind == SymbolKind::CONSTANT {
        "constant".to_owned()
    } else if kind == SymbolKind::STRING {
        "string".to_owned()
    } else if kind == SymbolKind::NUMBER {
        "number".to_owned()
    } else if kind == SymbolKind::BOOLEAN {
        "boolean".to_owned()
    } else if kind == SymbolKind::ARRAY {
        "array".to_owned()
    } else if kind == SymbolKind::OBJECT {
        "object".to_owned()
    } else if kind == SymbolKind::KEY {
        "key".to_owned()
    } else if kind == SymbolKind::NULL {
        "null".to_owned()
    } else if kind == SymbolKind::ENUM_MEMBER {
        "enum_member".to_owned()
    } else if kind == SymbolKind::STRUCT {
        "struct".to_owned()
    } else if kind == SymbolKind::EVENT {
        "event".to_owned()
    } else if kind == SymbolKind::OPERATOR {
        "operator".to_owned()
    } else if kind == SymbolKind::TYPE_PARAMETER {
        "type_parameter".to_owned()
    } else {
        serde_json::to_value(kind)
            .ok()
            .and_then(|value| value.as_i64().map(|raw| format!("unknown_{raw}")))
            .unwrap_or_else(|| "unknown".to_owned())
    }
}

fn normalize_location(location: lsp_types::Location) -> DocumentLocation {
    DocumentLocation {
        document_path: uri_to_path(&location.uri),
        range: normalize_range(location.range),
    }
}

fn normalize_range(range: Range) -> TextRange {
    TextRange {
        start: TextPosition {
            line: range.start.line,
            character: range.start.character,
        },
        end: TextPosition {
            line: range.end.line,
            character: range.end.character,
        },
    }
}

fn uri_to_path(uri: &Uri) -> PathBuf {
    let raw = uri.as_str();
    let Some(path) = raw.strip_prefix("file://") else {
        return PathBuf::from(raw);
    };
    // Keep the two leading separators of a UNC authority. Local drives
    // have an extra URI slash, and the colon can be percent-encoded.
    #[cfg(windows)]
    let path = match path.split_once('/') {
        Some((host, _)) if host.eq_ignore_ascii_case("localhost") => &path[host.len()..],
        Some((host, _)) if !host.is_empty() => &raw["file:".len()..],
        _ => path,
    };
    let decoded = percent_decode_path(path);
    #[cfg(windows)]
    if matches!(decoded.as_bytes(), [b'/', drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
        return PathBuf::from(&decoded[1..]);
    }
    PathBuf::from(decoded)
}

fn percent_decode_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = from_hex_digit(bytes[index + 1]);
            let low = from_hex_digit(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }

        decoded.push(bytes[index]);
        index += 1;
    }

    String::from_utf8_lossy(&decoded).into_owned()
}

fn from_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn normalize_workspace_edit(edit: WorkspaceEdit) -> WorkspaceEditSummary {
    let mut changes = Vec::new();

    if let Some(document_changes) = edit.document_changes {
        match document_changes {
            DocumentChanges::Edits(edits) => {
                for edit in edits {
                    changes.push(WorkspaceChangeSummary::TextEdits {
                        document_path: uri_to_path(&edit.text_document.uri),
                        edits: edit
                            .edits
                            .into_iter()
                            .map(|e| match e {
                                OneOf::Left(text_edit) => normalize_text_edit(text_edit),
                                OneOf::Right(annotated) => normalize_text_edit(annotated.text_edit),
                            })
                            .collect(),
                    });
                }
            }
            DocumentChanges::Operations(ops) => {
                for op in ops {
                    match op {
                        DocumentChangeOperation::Edit(edit) => {
                            changes.push(WorkspaceChangeSummary::TextEdits {
                                document_path: uri_to_path(&edit.text_document.uri),
                                edits: edit
                                    .edits
                                    .into_iter()
                                    .map(|e| match e {
                                        OneOf::Left(text_edit) => normalize_text_edit(text_edit),
                                        OneOf::Right(annotated) => {
                                            normalize_text_edit(annotated.text_edit)
                                        }
                                    })
                                    .collect(),
                            });
                        }
                        DocumentChangeOperation::Op(op) => match op {
                            ResourceOp::Create(CreateFile { uri, .. }) => {
                                changes.push(WorkspaceChangeSummary::CreateFile {
                                    path: uri_to_path(&uri),
                                });
                            }
                            ResourceOp::Rename(RenameFile {
                                old_uri, new_uri, ..
                            }) => {
                                changes.push(WorkspaceChangeSummary::RenameFile {
                                    old_path: uri_to_path(&old_uri),
                                    new_path: uri_to_path(&new_uri),
                                });
                            }
                            ResourceOp::Delete(DeleteFile { uri, .. }) => {
                                changes.push(WorkspaceChangeSummary::DeleteFile {
                                    path: uri_to_path(&uri),
                                });
                            }
                        },
                    }
                }
            }
        }
    } else if let Some(text_changes) = edit.changes {
        for (uri, edits) in text_changes {
            changes.push(WorkspaceChangeSummary::TextEdits {
                document_path: uri_to_path(&uri),
                edits: edits.into_iter().map(normalize_text_edit).collect(),
            });
        }
    }

    WorkspaceEditSummary { changes }
}

fn normalize_text_edit(edit: TextEdit) -> TextEditSummary {
    TextEditSummary {
        range: normalize_range(edit.range),
        new_text: edit.new_text,
    }
}

#[tool_router]
impl RustAnalyzerMcpServer {
    #[tool(
        name = "warm_workspace",
        description = "At the start of Rust work, schedule saved analysis for the intended absolute workspace root while reading documentation. No polling is needed. Normal queries join the same launch.",
        annotations(
            title = "Warm Rust Workspace",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn warm_workspace(
        &self,
        params: Parameters<WorkspaceRootInput>,
    ) -> Result<Json<ReadOnlyToolResult<WarmupState>>, ErrorData> {
        let data = self
            .state
            .warm(params.0.workspace_root)
            .await
            .map_err(|error| error.with_operation("warm_workspace"))?;
        Ok(Json(ReadOnlyToolResult {
            data,
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "analyzer_metrics",
        description = "Read aggregate runtime counters without starting an analyzer or refreshing its idle timer.",
        annotations(
            title = "Analyzer Metrics",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn analyzer_metrics(
        &self,
    ) -> Result<Json<ReadOnlyToolResult<AnalyzerMetrics>>, ErrorData> {
        Ok(Json(ReadOnlyToolResult {
            data: self.state.metrics()?,
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "hover",
        description = "Inspect hover information for a symbol in a workspace document. Works on saved files without open_document; use open_document only to analyze unsaved or in-memory content.",
        annotations(
            title = "Hover",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn hover(
        &self,
        params: Parameters<DocumentPositionInput>,
    ) -> Result<Json<ReadOnlyToolResult<Option<HoverSummary>>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let position = to_lsp_position(params.position);
        let result = self
            .read_workspace(workspace_root, "hover", move |session| {
                session.hover(&document_path, position)
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: result.map(normalize_hover),
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "definitions",
        description = "Resolve definition locations for a symbol in a workspace document. Works on saved files without open_document; use open_document only to analyze unsaved or in-memory content.",
        annotations(
            title = "Definitions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn definitions(
        &self,
        params: Parameters<DocumentPositionInput>,
    ) -> Result<Json<ReadOnlyToolResult<Vec<DocumentLocation>>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let position = to_lsp_position(params.position);
        let result = self
            .read_workspace(workspace_root, "definitions", move |session| {
                session.goto_definition(&document_path, position)
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: normalize_definitions(result),
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "references",
        description = "List references for a symbol in a workspace document. Works on saved files without open_document; use open_document only to analyze unsaved or in-memory content.",
        annotations(
            title = "References",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn references(
        &self,
        params: Parameters<DocumentPositionInput>,
    ) -> Result<Json<ReadOnlyToolResult<Vec<DocumentLocation>>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let position = to_lsp_position(params.position);
        let result: Option<Vec<lsp_types::Location>> = self
            .read_workspace(workspace_root, "references", move |session| {
                session.references(&document_path, position, true)
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: result
                .unwrap_or_default()
                .into_iter()
                .map(normalize_location)
                .collect(),
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "workspace_symbols",
        description = "Search for symbols in a registered workspace root.",
        annotations(
            title = "Workspace Symbols",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn workspace_symbols(
        &self,
        params: Parameters<WorkspaceQueryInput>,
    ) -> Result<Json<ReadOnlyToolResult<Vec<SymbolSummary>>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let query = params.query;
        let result = self
            .read_workspace(workspace_root, "workspace_symbols", move |session| {
                session.workspace_symbols(query)
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: normalize_workspace_symbols(result),
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "analyzer_status",
        description = "Read the rust-analyzer status string for a document or workspace.",
        annotations(
            title = "Analyzer Status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn analyzer_status(
        &self,
        params: Parameters<AnalyzerStatusInput>,
    ) -> Result<Json<ReadOnlyToolResult<AnalyzerStatusSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = params
            .document_path
            .map(checked_document_path)
            .transpose()?;
        let status = self
            .read_workspace(workspace_root, "analyzer_status", move |session| {
                session.analyzer_status(document_path.as_ref())
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: AnalyzerStatusSummary { status },
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "view_syntax_tree",
        description = "Inspect the syntax tree for a document in a registered workspace root.",
        annotations(
            title = "Syntax Tree",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn view_syntax_tree(
        &self,
        params: Parameters<DocumentInput>,
    ) -> Result<Json<ReadOnlyToolResult<SyntaxTreeSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let tree = self
            .read_workspace(workspace_root, "view_syntax_tree", move |session| {
                session.view_syntax_tree(&document_path)
            })
            .await?;

        Ok(Json(ReadOnlyToolResult {
            data: SyntaxTreeSummary { tree },
            execution: Default::default(),
        }))
    }

    #[tool(
        name = "open_document",
        description = "Open an in-memory document for this connection. All tools for this workspace see the private buffers until closed. Saved files need no open_document call.",
        annotations(
            title = "Open Document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn open_document(
        &self,
        params: Parameters<OpenDocumentInput>,
    ) -> Result<Json<MutatingToolResult<OpenDocumentSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let language_id = params.language_id.unwrap_or_else(|| "rust".to_owned());
        let text = params.text;
        let result = self
            .with_workspace_session_blocking(workspace_root, Operation::Open, move |session| {
                let tracked = session.open_document(&document_path, language_id, 0, text)?;
                Ok(OpenDocumentSummary {
                    document_path: tracked.path.clone(),
                    version: tracked.version(),
                })
            })
            .await?;

        Ok(Json(MutatingToolResult {
            data: result,
            execution: Default::default(),
            workspace_edit: None,
        }))
    }

    #[tool(
        name = "change_document",
        description = "Replace the full contents of an already-open document. The version must be strictly greater than the previous version.",
        annotations(
            title = "Change Document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn change_document(
        &self,
        params: Parameters<ChangeDocumentInput>,
    ) -> Result<Json<MutatingToolResult<ChangeDocumentSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let version = params.version;
        let text = params.text;
        let operation = Operation::Document("change_document", document_path.clone());
        let result = self
            .with_workspace_session_blocking(workspace_root, operation, move |session| {
                let tracked = session.change_document(&document_path, version, text)?;
                Ok(ChangeDocumentSummary {
                    document_path: tracked.path.clone(),
                    version: tracked.version(),
                })
            })
            .await?;

        Ok(Json(MutatingToolResult {
            data: result,
            execution: Default::default(),
            workspace_edit: None,
        }))
    }

    #[tool(
        name = "replace_document",
        description = "Replace the full contents of an already-open document. The version is auto-incremented internally.",
        annotations(
            title = "Replace Document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn replace_document(
        &self,
        params: Parameters<ReplaceDocumentInput>,
    ) -> Result<Json<MutatingToolResult<ChangeDocumentSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let text = params.text;
        let operation = Operation::Document("replace_document", document_path.clone());
        let result = self
            .with_workspace_session_blocking(workspace_root, operation, move |session| {
                let tracked = session.replace_document(&document_path, text)?;
                Ok(ChangeDocumentSummary {
                    document_path: tracked.path.clone(),
                    version: tracked.version(),
                })
            })
            .await?;

        Ok(Json(MutatingToolResult {
            data: result,
            execution: Default::default(),
            workspace_edit: None,
        }))
    }

    #[tool(
        name = "close_document",
        description = "Stop synchronizing an open document with the workspace rust-analyzer session and release its tracked state. Idempotent: closing an already-closed document succeeds with already_closed set to true.",
        annotations(
            title = "Close Document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn close_document(
        &self,
        params: Parameters<DocumentInput>,
    ) -> Result<Json<MutatingToolResult<CloseDocumentSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let result = self
            .state
            .close_document(workspace_root, document_path)
            .await?;

        Ok(Json(MutatingToolResult {
            data: result,
            execution: Default::default(),
            workspace_edit: None,
        }))
    }

    #[tool(
        name = "rename_symbol",
        description = "Preview a symbol rename across this connection's workspace view. Returns edits without applying them to files or buffers.",
        annotations(
            title = "Preview Rename",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn rename_symbol(
        &self,
        params: Parameters<RenameSymbolInput>,
    ) -> Result<Json<MutatingToolResult<RenameSummary>>, ErrorData> {
        let params = params.0;
        let workspace_root = params.workspace_root;
        let document_path = checked_document_path(params.document_path)?;
        let position = to_lsp_position(params.position);
        let new_name = params.new_name;
        let (summary, edit) = self
            .read_workspace(workspace_root, "rename_symbol", move |session| {
                let workspace_edit = session.rename(&document_path, position, &new_name)?;
                Ok((
                    RenameSummary {
                        new_name: new_name.clone(),
                    },
                    workspace_edit,
                ))
            })
            .await?;

        Ok(Json(MutatingToolResult {
            data: summary,
            execution: Default::default(),
            workspace_edit: edit.map(normalize_workspace_edit),
        }))
    }

    #[tool(
        name = "reload_workspace",
        description = "Ask rust-analyzer to reload the workspace configuration. Use this after Cargo.toml or project-level configuration changes.",
        annotations(
            title = "Reload Workspace",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn reload_workspace(
        &self,
        params: Parameters<WorkspaceRootInput>,
    ) -> Result<Json<MutatingToolResult<()>>, ErrorData> {
        self.state.reload_workspace(params.0.workspace_root).await?;

        Ok(Json(MutatingToolResult {
            data: (),
            execution: Default::default(),
            workspace_edit: None,
        }))
    }

    #[tool(
        name = "rebuild_proc_macros",
        description = "Trigger a rebuild of procedural macros for the workspace. Use this after changing proc-macro crate source.",
        annotations(
            title = "Rebuild Proc Macros",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn rebuild_proc_macros(
        &self,
        params: Parameters<WorkspaceRootInput>,
    ) -> Result<Json<MutatingToolResult<()>>, ErrorData> {
        self.with_workspace_session_blocking(
            params.0.workspace_root,
            Operation::RebuildProcMacros,
            WorkspaceSession::rebuild_proc_macros,
        )
        .await?;

        Ok(Json(MutatingToolResult {
            data: (),
            execution: Default::default(),
            workspace_edit: None,
        }))
    }
}

impl ServerHandler for RustAnalyzerMcpServer {
    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let cancellation = context.ct.clone();
        let document_edit = matches!(
            request.name.as_ref(),
            "open_document" | "change_document" | "replace_document" | "close_document"
        );
        let call = ToolCallContext::new(self, request, context);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                if document_edit {
                    // The blocking callback may already have committed the edit.
                    return Err(ServerError::cancelled(
                        "document operation cancelled, outcome unknown, do not replay",
                    ).retriable(false).into());
                }
                Err(ServerError::cancelled("tool call cancelled").into())
            }
            result = self.tool_router.call(call) => result,
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tool_router.list_all()))
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: ProtocolVersion::default(),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            instructions: Some(
                "Call warm_workspace once when starting Rust work on a known root. Continue other work immediately. Navigation shares the same saved analyzer."
                    .into(),
            ),
            server_info: rmcp::model::Implementation::from_build_env(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{percent_decode_path, symbol_kind_name, uri_to_path};
    use lsp_types::{SymbolKind, Uri};
    use std::path::PathBuf;
    use std::str::FromStr;

    #[test]
    fn file_uris_are_percent_decoded_before_path_conversion() {
        let uri = Uri::from_str("file:///tmp/workspace/src/with%20space.rs").expect("valid uri");
        assert_eq!(
            uri_to_path(&uri),
            PathBuf::from("/tmp/workspace/src/with space.rs")
        );
    }

    #[cfg(windows)]
    #[test]
    fn drive_uris_return_reusable_absolute_paths() {
        for (raw, expected) in [
            ("file:///e:/src/lib.rs", r"e:\src\lib.rs"),
            ("file:///C%3A/my%20crate/%C3%A9.rs", r"C:\my crate\é.rs"),
            ("file://localhost/D:/src/main.rs", r"D:\src\main.rs"),
        ] {
            let path = uri_to_path(&Uri::from_str(raw).unwrap());
            assert!(path.is_absolute(), "{path:?}");
            assert_eq!(path, PathBuf::from(expected));
        }
    }

    #[cfg(windows)]
    #[test]
    fn unc_uris_keep_the_server_and_share() {
        for raw in ["file://host/share/a%20b.rs", "file:////host/share/a%20b.rs"] {
            let path = uri_to_path(&Uri::from_str(raw).unwrap());
            assert_eq!(path, PathBuf::from(r"\\host\share\a b.rs"));
        }
    }

    #[test]
    fn non_drive_paths_keep_their_leading_slash() {
        for path in ["/src/lib.rs", "/a:relative", "/1:/src"] {
            let uri = Uri::from_str(&format!("file://{path}")).unwrap();
            assert_eq!(uri_to_path(&uri), PathBuf::from(path));
        }
    }

    #[test]
    fn invalid_percent_sequences_are_preserved() {
        assert_eq!(
            percent_decode_path("/tmp/workspace/src/percent%2G.rs"),
            "/tmp/workspace/src/percent%2G.rs"
        );
    }

    #[test]
    fn symbol_kind_names_are_stable_for_known_variants() {
        assert_eq!(symbol_kind_name(SymbolKind::FUNCTION), "function");
        assert_eq!(symbol_kind_name(SymbolKind::ENUM_MEMBER), "enum_member");
        assert_eq!(
            symbol_kind_name(SymbolKind::TYPE_PARAMETER),
            "type_parameter"
        );
    }

    #[test]
    fn symbol_kind_names_fallback_for_unknown_variants() {
        let unknown = serde_json::from_value(serde_json::json!(99)).expect("unknown symbol kind");
        assert_eq!(symbol_kind_name(unknown), "unknown_99");
    }
}
