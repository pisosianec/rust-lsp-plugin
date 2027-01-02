//! Pull diagnostics and read-only refactorings. Keep every dependent request
//! inside one registry read so that it observes the same private buffers.

mod actions;
mod batch;
mod preview;
#[cfg(test)]
mod tests;

use super::query::*;
use super::*;
use lsp_types::{
    DiagnosticSeverity, DocumentDiagnosticReport, DocumentDiagnosticReportKind, NumberOrString,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use snapshot::Snapshot;
use std::time::SystemTime;

type QueryResult<T = Value> = Result<T, WorkspaceSessionError>;
pub(super) const MAX_DOCUMENTS: usize = 32;
const MAX_SSR_QUERY_BYTES: usize = 16 * 1024;
const MAX_SSR_SELECTIONS: usize = 256;

#[derive(Deserialize, JsonSchema)]
struct Target {
    workspace_root: PathBuf,
    document_path: PathBuf,
    /// Require this open-buffer version. Omit for saved files.
    expected_version: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
struct DiagnosticsInput {
    /// Absolute Cargo workspace root.
    workspace_root: PathBuf,
    /// One file with source and version metadata. Omit when using document_paths.
    document_path: Option<PathBuf>,
    /// Prefer one list of 1-32 workspace-relative paths for a compact report.
    document_paths: Option<Vec<PathBuf>>,
    /// Require an open-buffer version with document_path only.
    expected_version: Option<i32>,
    #[serde(flatten)]
    filter: Filter,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct Filter {
    severity: Option<Severity>,
    /// Exact code (including numeric codes as strings).
    code: Option<String>,
    /// Include related documents and messages (default true).
    related: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct ActionsInput {
    #[serde(flatten)]
    target: Target,
    /// Use equal endpoints at the cursor.
    range: TextRange,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct ResolveInput {
    #[serde(flatten)]
    request: ActionsInput,
    /// From code_actions for this exact document and range.
    action_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SsrInput {
    #[serde(flatten)]
    target: Target,
    /// Resolve paths relative to this position.
    position: TextPosition,
    query: String,
    #[serde(default)]
    parse_only: bool,
    /// Nonempty ranges in this document. Omit for workspace-wide search.
    #[serde(default)]
    selections: Vec<TextRange>,
    #[serde(flatten)]
    page: Page,
}

#[tool_router(router = diagnostics_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    #[tool(
        description = "Check changed Rust files together with document_paths (1-32 per workspace). Returns checked, unfiltered errors, reliable and only files with findings or incomplete analysis. Use document_path instead for one versioned report. Excludes Cargo and Clippy.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn diagnostics(
        &self,
        params: Parameters<DiagnosticsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let DiagnosticsInput {
            workspace_root,
            document_path,
            document_paths,
            expected_version,
            filter,
            page,
        } = params.0;
        if filter
            .code
            .as_deref()
            .is_some_and(|code| code.trim().is_empty())
        {
            return Err(ServerError::invalid_input("diagnostic code cannot be empty").into());
        }
        let path = match (document_path, document_paths) {
            (Some(path), None) => checked_document_path(path)?,
            (None, Some(paths)) => {
                if expected_version.is_some() {
                    return Err(ServerError::invalid_input(
                        "expected_version requires document_path",
                    )
                    .into());
                }
                let paths = paths
                    .into_iter()
                    .map(checked_document_path)
                    .collect::<Result<Vec<_>, _>>()?;
                return self
                    .read_workspace(workspace_root, "diagnostics", move |s| {
                        response(batch::check(s, paths, filter, page)?)
                    })
                    .await;
            }
            _ => {
                return Err(ServerError::invalid_input(
                    "provide either document_path or document_paths",
                )
                .into());
            }
        };
        self.query(workspace_root, "diagnostics", move |s| {
            require(s, "diagnosticProvider")?;
            let doc = Snapshot::capture(s, &path, expected_version)?;
            let (report, reason) = pull(s, &doc)?;
            let diagnostics = filter.collect(report, &path)?;
            doc.check_unchanged()?;
            let (items, page) = page.items(diagnostics.items)?;
            Ok(json!({"data":{
                "version":doc.version, "source":doc.source(), "errors":diagnostics.errors,
                "reliable":reason.is_none(), "incomplete_reason":reason, "items":items
            }, "page":page}))
        })
        .await
    }

    #[tool(
        description = "List Rust assists and quick fixes for a range. Pass action_id and the same range to resolve_code_action for an edit preview.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn code_actions(
        &self,
        params: Parameters<ActionsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.actions(params.0, None).await
    }

    #[tool(
        description = "Preview one code action against the current version. Never executes commands or applies edits.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn resolve_code_action(
        &self,
        params: Parameters<ResolveInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.actions(params.0.request, Some(params.0.action_id))
            .await
    }

    #[tool(
        description = "Preview structural search and replace (pattern ==>> replacement). No writes. Without selections the search covers the workspace.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn ssr(&self, params: Parameters<SsrInput>) -> Result<CallToolResult, ErrorData> {
        let SsrInput {
            target,
            position,
            query,
            parse_only,
            selections,
            page,
        } = params.0;
        let path = checked_document_path(target.document_path)?;
        check_ssr_limits(&query, selections.len())?;
        let position = to_lsp_position(position);
        let mut selections: Vec<_> = selections.into_iter().map(to_lsp_range).collect();
        self.query(target.workspace_root, "ssr", move |s| {
            require(s, "experimental.ssr")?;
            let doc = Snapshot::capture(s, &path, target.expected_version)?;
            byte_offset(&doc.text, position)?;
            actions::validate_selections(&doc.text, &mut selections)?;
            let dispatched = SystemTime::now();
            let edit = s.request("experimental/ssr", json!({
                "query":query, "parseOnly":parse_only, "textDocument":doc.id, "position":position, "selections":selections
            }))?;
            let mut result = preview::edits(s, &doc, edit, &selections, page, dispatched)?;
            result["data"]["parse_only"] = json!(parse_only);
            Ok(result)
        }).await
    }
}

fn check_ssr_limits(query: &str, selections: usize) -> Result<(), ServerError> {
    if query.len() > MAX_SSR_QUERY_BYTES || query.trim().is_empty() {
        return Err(ServerError::invalid_input(
            "expected a nonempty SSR query up to 16 KiB",
        ));
    }
    if selections > MAX_SSR_SELECTIONS {
        return Err(ServerError::invalid_input(
            "SSR accepts up to 256 selections",
        ));
    }
    Ok(())
}

// Unknown file, disabled diagnostics, a non-local dependency, and an unloaded
// VFS can all produce the same empty full report. Keep unfamiliar status formats
// conservative and never expose the status text (it can include the environment).
fn incomplete_reason(
    status: &str,
    before: Option<u64>,
    after: Option<u64>,
) -> Option<&'static str> {
    if before.is_none() || before != after {
        return Some("analysis changed, is incomplete or its health is unknown");
    }
    if !local_crate(status) {
        return Some("no local crate was confirmed for this file");
    }
    let Some((_, configuration)) = status.split_once("Configuration:") else {
        return Some("cannot confirm analyzer configuration");
    };
    // Config's Debug output omits unset fields. Source-root overrides are
    // not attributable to this file, so treat any explicit disable as a risk.
    let disabled = configuration
        .split("diagnostics_enable")
        .skip(1)
        .any(|suffix| {
            suffix
                .trim_start()
                .strip_prefix(':')
                .is_some_and(|value| value.trim_start().starts_with("false"))
        });
    disabled.then_some("analyzer configuration disables diagnostics in at least one scope")
}

fn local_crate(status: &str) -> bool {
    status
        .split_once("Analysis:\n")
        .is_some_and(|(_, analysis)| {
            analysis
                .lines()
                .take_while(|line| !line.starts_with("Version:"))
                .any(|line| line.starts_with("    Origin: Local "))
        })
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    fn from_lsp(severity: DiagnosticSeverity) -> QueryResult<Self> {
        match severity {
            DiagnosticSeverity::ERROR => Ok(Self::Error),
            DiagnosticSeverity::WARNING => Ok(Self::Warning),
            DiagnosticSeverity::INFORMATION => Ok(Self::Information),
            DiagnosticSeverity::HINT => Ok(Self::Hint),
            _ => Err(protocol("unknown diagnostic severity")),
        }
    }
}

struct Diagnostics {
    errors: usize,
    items: Vec<Value>,
}

fn pull(
    s: &WorkspaceSession,
    doc: &Snapshot<'_>,
) -> QueryResult<(DocumentDiagnosticReport, Option<&'static str>)> {
    extension(s, "analyzerStatus")?;
    let revision = s.analysis_revision();
    // rust-analyzer's resultId is constant, even for excluded files.
    // Request a full report and never reuse it across calls.
    let report = s.typed_request("textDocument/diagnostic", json!({"textDocument":doc.id}))?;
    let status = s.analyzer_status(Some(&doc.path))?;
    Ok((
        report,
        incomplete_reason(&status, revision, s.analysis_revision()),
    ))
}

impl Filter {
    fn collect(&self, report: DocumentDiagnosticReport, path: &Path) -> QueryResult<Diagnostics> {
        collect(
            report,
            path,
            self.severity,
            self.code.as_deref(),
            self.related.unwrap_or(true),
        )
    }
}

fn collect(
    report: DocumentDiagnosticReport,
    path: &Path,
    severity: Option<Severity>,
    code: Option<&str>,
    related: bool,
) -> QueryResult<Diagnostics> {
    let DocumentDiagnosticReport::Full(report) = report else {
        return Err(not_ready(
            "diagnostic response did not include a full report",
        ));
    };
    let mut reports = vec![(
        path.to_owned(),
        report.full_document_diagnostic_report.items,
    )];
    if related {
        for (uri, report) in report.related_documents.unwrap_or_default() {
            let DocumentDiagnosticReportKind::Full(full) = report else {
                return Err(not_ready("related diagnostic report was incomplete"));
            };
            reports.push((uri_to_path(&uri), full.items));
        }
        reports[1..].sort_by(|a, b| a.0.cmp(&b.0));
    }
    let mut errors = 0;
    let mut items = Vec::new();
    for (document_path, messages) in reports {
        for message in messages {
            let level = message.severity.map(Severity::from_lsp).transpose()?;
            let id = message.code.map(|id| match id {
                NumberOrString::String(id) => id,
                NumberOrString::Number(id) => id.to_string(),
            });
            errors += usize::from(level == Some(Severity::Error));
            if severity.is_some() && level != severity || code.is_some() && id.as_deref() != code {
                continue;
            }
            let mut item = json!({
                "document_path":document_path, "range":normalize_range(message.range), "message":message.message,
                "severity":level, "code":id, "source":message.source
            });
            if related && let Some(info) = message.related_information {
                item["related_information"] = Value::Array(
                    info.into_iter()
                        .map(|info| {
                            json!({
                                "location":normalize_location(info.location), "message":info.message
                            })
                        })
                        .collect(),
                );
            }
            items.push(item);
        }
    }
    Ok(Diagnostics { errors, items })
}
