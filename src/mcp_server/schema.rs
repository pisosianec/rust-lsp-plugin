//! MCP-facing input and output schemas shared across rust-analyzer tools.
//!
//! The shaping rules in this module are intentional:
//! - inputs use workspace/document/path primitives instead of raw JSON-RPC envelopes
//! - outputs use normalized summaries instead of raw LSP union payloads
//! - cancellation and progress surface through a shared execution summary
//! - mutating tools expose workspace-edit effects separately from the logical payload

use rmcp::model::ToolAnnotations;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Common behavior categories used when annotating MCP tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolSemantics {
    /// The tool observes server state without mutating files or workspace state.
    ReadOnly,
    /// The tool mutates state or proposes edits.
    Mutating {
        /// Whether the mutation may remove or overwrite user state.
        destructive: bool,
        /// Whether repeating the same call leaves state unchanged after the first application.
        idempotent: bool,
    },
}

impl ToolSemantics {
    /// Builds rmcp tool annotations that match the declared semantics.
    pub fn annotations(self, title: impl Into<String>) -> ToolAnnotations {
        self.hints(ToolAnnotations::with_title(title))
    }

    pub(super) fn hints(self, annotations: ToolAnnotations) -> ToolAnnotations {
        match self {
            Self::ReadOnly => annotations
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
            Self::Mutating {
                destructive,
                idempotent,
            } => annotations
                .read_only(false)
                .destructive(destructive)
                .idempotent(idempotent)
                .open_world(false),
        }
    }
}

/// Identifies a registered rust-analyzer workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceRootInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
}

/// Identifies a specific document inside a registered workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
}

/// Identifies an optional document inside a registered workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnalyzerStatusInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Optional path relative to workspace_root, or absolute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_path: Option<PathBuf>,
}

/// Zero-based line and UTF-8 byte column. A range used as a point selects its start.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "PositionInput", into = "String")]
pub struct TextPosition {
    /// Zero-based line number.
    pub line: u32,
    /// Zero-based UTF-8 byte offset on the line.
    pub character: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum PositionInput {
    /// Zero-based line:byte, or a returned range to select its start.
    Text(#[schemars(regex(pattern = r"^[0-9]+:[0-9]+(-[0-9]+:[0-9]+)?$"))] String),
    Object {
        line: u32,
        character: u32,
    },
}

impl TextPosition {
    pub(super) fn parse(text: &str) -> Result<Self, &'static str> {
        let invalid = "expected a zero-based line:byte";
        let (line, column) = text.split_once(':').ok_or(invalid)?;
        let number = |value: &str| {
            let value = value.trim();
            if !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid);
            }
            value.parse::<u32>().map_err(|_| invalid)
        };
        Ok(Self {
            line: number(line)?,
            character: number(column)?,
        })
    }
}

impl TryFrom<PositionInput> for TextPosition {
    type Error = &'static str;

    fn try_from(input: PositionInput) -> Result<Self, Self::Error> {
        match input {
            PositionInput::Object { line, character } => Ok(Self { line, character }),
            PositionInput::Text(text) if text.contains('-') => Ok(TextRange::parse(&text)?.start),
            PositionInput::Text(text) => Self::parse(&text),
        }
    }
}

impl From<TextPosition> for String {
    fn from(point: TextPosition) -> Self {
        format!("{}:{}", point.line, point.character)
    }
}

pub(super) fn compact_output(schema: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    // rmcp generates OpenAPI nullable flags. JSON Schema validators need
    // null in the type union for fields such as the final page's cursor.
    if schema.remove("nullable") == Some(Value::Bool(true))
        && let Some(kind @ Value::String(_)) = schema.get_mut("type")
    {
        *kind = Value::Array(vec![kind.take(), Value::String("null".into())]);
    }
    schema.retain(|key, value| {
        if matches!(key.as_str(), "description" | "title") && value.is_string() {
            return false;
        }
        match value {
            Value::Object(object) => compact_output(object),
            Value::Array(items) => {
                for item in items.iter_mut().filter_map(Value::as_object_mut) {
                    compact_output(item);
                }
            }
            _ => {}
        }
        true
    });
}

/// Zero-based, end-exclusive range. Only MCP uses compact coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RangeInput", into = "String")]
pub struct TextRange {
    /// Inclusive start position.
    pub start: TextPosition,
    /// Exclusive end position.
    pub end: TextPosition,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum RangeInput {
    /// Inclusive start and exclusive end in zero-based UTF-8 bytes.
    Text(#[schemars(regex(pattern = r"^[0-9]+:[0-9]+-[0-9]+:[0-9]+$"))] String),
    Object {
        start: TextPosition,
        end: TextPosition,
    },
}

impl TextRange {
    pub(super) fn parse(text: &str) -> Result<Self, &'static str> {
        let (start, end) = text.split_once('-').ok_or("expected line:byte-line:byte")?;
        Self::checked(TextPosition::parse(start)?, TextPosition::parse(end)?)
    }

    fn checked(start: TextPosition, end: TextPosition) -> Result<Self, &'static str> {
        if start > end {
            return Err("range ends before its start");
        }
        Ok(Self { start, end })
    }
}

impl TryFrom<RangeInput> for TextRange {
    type Error = &'static str;

    fn try_from(input: RangeInput) -> Result<Self, Self::Error> {
        match input {
            RangeInput::Text(text) => Self::parse(&text),
            RangeInput::Object { start, end } => Self::checked(start, end),
        }
    }
}

impl From<TextRange> for String {
    fn from(range: TextRange) -> Self {
        format!(
            "{}:{}-{}:{}",
            range.start.line, range.start.character, range.end.line, range.end.character
        )
    }
}

/// Identifies a position within a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentPositionInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
    /// Zero-based position within the target document.
    pub position: TextPosition,
}

/// Input shared by query-style workspace tools such as symbol search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceQueryInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Search string interpreted by the downstream tool.
    pub query: String,
}

/// Representative mutating input for rename-style operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameSymbolInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
    /// Zero-based position of the symbol being renamed.
    pub position: TextPosition,
    /// Replacement symbol name.
    pub new_name: String,
}

/// Normalized link to a location in source code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentLocation {
    /// Workspace-relative when the document shares the root volume.
    #[serde(serialize_with = "super::paths::serialize")]
    pub document_path: PathBuf,
    /// Range inside the target document.
    #[schemars(with = "String")]
    pub range: TextRange,
}

/// Normalized hover content kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum HoverContent {
    /// Markdown-formatted hover body.
    Markdown(String),
    /// Plain text hover body.
    PlainText(String),
}

/// Representative read-only hover output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HoverSummary {
    /// Human-meaningful hover contents.
    pub contents: HoverContent,
    /// Optional source range associated with the hover.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub range: Option<TextRange>,
}

/// Representative workspace symbol output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SymbolSummary {
    /// Symbol name as displayed to callers.
    pub name: String,
    /// Human-readable kind label.
    pub kind: String,
    /// Optional container name such as a module or type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    /// Source location for the symbol.
    pub location: DocumentLocation,
}

/// Result of a non-blocking request to warm saved analysis.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WarmupState {
    /// The worker has accepted a new launch.
    Scheduled,
    /// The current analyzer can already serve this workspace.
    Ready,
    /// A request already owns the workspace or the warmup limit was reached.
    Busy,
    /// This connection is using private documents.
    Private,
}

/// Aggregate, in-memory counters for the current host configuration.
#[derive(Clone, Copy, Default, Serialize, JsonSchema)]
pub struct AnalyzerMetrics {
    /// Saved session launch attempts, including failures.
    pub starts: u64,
    /// Saved session launches currently running.
    pub loading: u64,
    /// Saved launches requested through warm_workspace.
    pub warmups: u64,
    /// Failed saved launch attempts.
    pub startup_failures: u64,
    /// Total elapsed milliseconds for completed launch attempts.
    pub startup_ms: u64,
    /// Successful admissions to an existing saved session.
    pub reuses: u64,
    /// Live saved analyzers evicted due to inactivity.
    pub idle_evictions: u64,
    /// MCP reads that expired before dispatch, including queue time.
    pub read_timeouts: u64,
}

/// Representative analyzer-status output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AnalyzerStatusSummary {
    /// Human-readable analyzer status string.
    pub status: String,
}

/// Representative syntax-tree inspection output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SyntaxTreeSummary {
    /// Rendered syntax tree for the requested document.
    pub tree: String,
}

/// Most recent progress phase for a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolProgressPhase {
    /// Work has been accepted but not started.
    Queued,
    /// Work is currently running.
    Running,
    /// Work completed normally.
    Completed,
}

/// Final cancellation state returned by a tool, when cancellation surfaced to the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CancellationSummary {
    /// Whether cancellation was requested while the tool was running.
    pub requested: bool,
    /// Optional reason or source for the cancellation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Shared execution metadata carried by both read-only and mutating tool results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolExecutionSummary {
    /// Most recent known progress phase for the tool call.
    pub progress_phase: ToolProgressPhase,
    /// Optional latest progress message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_message: Option<String>,
    /// Cancellation information when relevant to the call outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancellation: Option<CancellationSummary>,
}

impl Default for ToolExecutionSummary {
    fn default() -> Self {
        Self {
            progress_phase: ToolProgressPhase::Completed,
            progress_message: None,
            cancellation: None,
        }
    }
}

/// Summary of one text edit without leaking the full LSP workspace-edit envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextEditSummary {
    /// Affected range in the target document.
    #[schemars(with = "String")]
    pub range: TextRange,
    /// Replacement text.
    pub new_text: String,
}

/// Normalized summary of workspace edit effects produced by mutating tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceChangeSummary {
    /// File text edits for an existing document.
    TextEdits {
        /// Workspace-relative when the document shares the root volume.
        #[serde(serialize_with = "super::paths::serialize")]
        document_path: PathBuf,
        /// Text edits that should be applied to the document.
        edits: Vec<TextEditSummary>,
    },
    /// File creation requested by the tool.
    CreateFile {
        /// Workspace-relative when the document shares the root volume.
        #[serde(serialize_with = "super::paths::serialize")]
        path: PathBuf,
    },
    /// File rename requested by the tool.
    RenameFile {
        /// Existing file path.
        #[serde(serialize_with = "super::paths::serialize")]
        old_path: PathBuf,
        /// Replacement file path.
        #[serde(serialize_with = "super::paths::serialize")]
        new_path: PathBuf,
    },
    /// File deletion requested by the tool.
    DeleteFile {
        /// Workspace-relative when the document shares the root volume.
        #[serde(serialize_with = "super::paths::serialize")]
        path: PathBuf,
    },
}

/// Shared workspace-edit summary used by mutating tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
pub struct WorkspaceEditSummary {
    /// Set of normalized file changes represented by the tool response.
    pub changes: Vec<WorkspaceChangeSummary>,
}

/// Shared wrapper for read-only tool responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReadOnlyToolResult<T> {
    /// Normalized tool payload.
    pub data: T,
    /// Shared execution metadata such as progress and cancellation.
    #[serde(default)]
    pub execution: ToolExecutionSummary,
}

/// Shared wrapper for mutating tool responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MutatingToolResult<T> {
    /// Normalized tool payload.
    pub data: T,
    /// Shared execution metadata such as progress and cancellation.
    #[serde(default)]
    pub execution: ToolExecutionSummary,
    /// Normalized workspace edits associated with the mutation, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_edit: Option<WorkspaceEditSummary>,
}

/// Input for opening a document and synchronizing its contents with rust-analyzer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenDocumentInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
    /// Language identifier for the document. Defaults to `"rust"` when omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language_id: Option<String>,
    /// Full text contents of the document.
    pub text: String,
}

/// Input for updating the full contents of an already-open document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeDocumentInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
    /// Monotonically increasing version for the document update.
    pub version: i32,
    /// Replacement full text of the document.
    pub text: String,
}

/// Summary returned after a document is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OpenDocumentSummary {
    /// Workspace-relative when the document shares the root volume.
    #[serde(serialize_with = "super::paths::serialize")]
    pub document_path: PathBuf,
    /// Version assigned to the opened document.
    pub version: i32,
}

/// Summary returned after a document is updated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeDocumentSummary {
    /// Workspace-relative when the document shares the root volume.
    #[serde(serialize_with = "super::paths::serialize")]
    pub document_path: PathBuf,
    /// New version of the document after the change.
    pub version: i32,
}

/// Input for replacing the full contents of an already-open document with auto-incremented version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReplaceDocumentInput {
    /// Absolute path to the workspace root managed by the server.
    pub workspace_root: PathBuf,
    /// Path relative to workspace_root, or absolute.
    pub document_path: PathBuf,
    /// Replacement full text of the document.
    pub text: String,
}

/// Summary returned after a document is closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CloseDocumentSummary {
    /// Workspace-relative when the document shares the root volume.
    #[serde(serialize_with = "super::paths::serialize")]
    pub document_path: PathBuf,
    /// True when the document was not open at the time of the call.
    pub already_closed: bool,
}

/// Summary returned after a rename operation completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RenameSummary {
    /// The new symbol name that was applied.
    pub new_name: String,
}
