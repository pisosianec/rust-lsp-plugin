//! Pull diagnostics and read-only refactorings. Keep every dependent request
//! inside one registry read so that it observes the same private buffers.

mod actions;
mod batch;
mod findings;
mod preview;
#[cfg(test)]
mod tests;

use super::query::*;
use super::*;
use findings::{Diagnostic, DiagnosticsOutput, Finding, Message, Related, Report};
use lsp_types::{
    DiagnosticSeverity, DocumentDiagnosticReport, DocumentDiagnosticReportKind, NumberOrString,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use snapshot::Snapshot;
use std::time::SystemTime;

type QueryResult<T> = Result<T, WorkspaceSessionError>;
pub(super) const MAX_DOCUMENTS: usize = 32;
const MAX_SSR_QUERY_BYTES: usize = 16 * 1024;
const MAX_SSR_SELECTIONS: usize = 256;

#[derive(Serialize, JsonSchema)]
struct DocumentResult<T, S = SnapshotInfo> {
    #[serde(flatten)]
    snapshot: S,
    #[serde(flatten)]
    result: T,
}

impl<T: Serialize + JsonSchema> Compact for DocumentResult<T> {
    type Output = DocumentResult<T, Option<SnapshotInfo>>;

    fn compact(self, _: &View) -> Self::Output {
        DocumentResult {
            snapshot: self.snapshot.compact(),
            result: self.result,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct Target<T> {
    #[serde(flatten)]
    selection: T,
    /// Require this open-buffer version. Omit for saved files.
    expected_version: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("oneOf" = [
    {"required":["document_path"]}, {"required":["loc"]}, {"required":["document_paths"]}
], "if" = {"required":["document_paths"]}, "then" = {"not":{"required":["expected_version"]}}))]
struct DiagnosticsInput {
    #[serde(flatten)]
    target: Target<input::OptionalFile>,
    /// Prefer one list of 1-32 workspace-relative paths for a compact report.
    #[schemars(length(min = 1, max = 32))]
    document_paths: Option<Vec<PathBuf>>,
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

type ActionsInput = input::PagedInput<Target<input::AtRange>>;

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
    target: Target<input::Point>,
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
        output_schema = plain_schema::<DiagnosticsOutput>(),
        description = "Check changed Rust files together with document_paths (1-32 per workspace). Returns checked, unfiltered errors, reliable and only files with findings or incomplete analysis. Use document_path instead for one versioned report. Excludes Cargo and Clippy."
    )]
    async fn diagnostics(
        &self,
        params: Parameters<input::Request<DiagnosticsInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        let DiagnosticsInput {
            target:
                Target {
                    selection,
                    expected_version,
                },
            document_paths,
            filter,
            page,
        } = input;
        if filter
            .code
            .as_deref()
            .is_some_and(|code| code.trim().is_empty())
        {
            return Err(ServerError::invalid_input("diagnostic code cannot be empty").into());
        }
        let path = match (selection.optional(&workspace_root)?, document_paths) {
            (Some(path), None) => path,
            (None, Some(paths)) => {
                // Bound the list before expanding the workspace root into each path.
                if !(1..=MAX_DOCUMENTS).contains(&paths.len()) {
                    return Err(ServerError::invalid_input("expected 1-32 document paths").into());
                }
                if expected_version.is_some() {
                    return Err(ServerError::invalid_input(
                        "expected_version requires document_path",
                    )
                    .into());
                }
                let paths = paths
                    .into_iter()
                    .map(|path| paths::resolve(&workspace_root, path))
                    .collect::<Result<Vec<_>, _>>()?;
                let result = self
                    .read_workspace(workspace_root, ToolId::Diagnostics, move |s| {
                        batch::check(s, paths, filter, page)
                    })
                    .await?;
                return response_views(result);
            }
            _ => {
                return Err(ServerError::invalid_input(
                    "provide either document_path or document_paths",
                )
                .into());
            }
        };
        self.query(workspace_root, ToolId::Diagnostics, move |s| {
            require(s, "diagnosticProvider")?;
            let doc = Snapshot::capture(s, &path, expected_version)?;
            let (report, reason) = pull(s, &doc)?;
            let diagnostics = filter.collect(report, &path)?;
            doc.check_unchanged()?;
            let (items, page) = page.items(diagnostics.items)?;
            Ok(Paged::new(
                Report {
                    snapshot: SnapshotInfo::from(&doc),
                    errors: diagnostics.errors,
                    reliable: reason.is_none(),
                    incomplete_reason: reason,
                    items,
                },
                page,
            ))
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<actions::ActionList>(),
        description = "List Rust assists and quick fixes for a range. Pass action_id and the same range to resolve_code_action for an edit preview."
    )]
    async fn code_actions(
        &self,
        params: Parameters<input::Request<ActionsInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        self.actions(root, input, ToolId::CodeActions, |_, actions| {
            actions.list()
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<preview::EditPreview<actions::Resolved>>(),
        description = "Preview one code action against the current version. Never executes commands or applies edits."
    )]
    async fn resolve_code_action(
        &self,
        params: Parameters<input::Request<ResolveInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, ResolveInput { request, action_id }) = params.0.split()?;
        self.actions(
            root,
            request,
            ToolId::ResolveCodeAction,
            move |s, actions| actions.resolve(s, &action_id),
        )
        .await
    }

    #[tool(
        output_schema = output_schema::<preview::EditPreview<preview::Ssr>>(),
        description = "Preview structural search and replace (pattern ==>> replacement). No writes. Without selections the search covers the workspace."
    )]
    async fn ssr(
        &self,
        params: Parameters<input::Request<SsrInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        let SsrInput {
            target,
            query,
            parse_only,
            selections,
            page,
        } = input;
        let (path, position) = target.selection.resolve(&root)?;
        check_ssr_limits(&query, selections.len())?;
        let position = to_lsp_position(position);
        let mut selections: Vec<_> = selections.into_iter().map(to_lsp_range).collect();
        self.query(root, ToolId::Ssr, move |s| {
            require(s, "experimental.ssr")?;
            let doc = Snapshot::capture(s, &path, target.expected_version)?;
            byte_offset(&doc.text, position)?;
            actions::validate_selections(&doc.text, &mut selections)?;
            let dispatched = SystemTime::now();
            let edit = s.request("experimental/ssr", json!({
                "query":query, "parseOnly":parse_only, "textDocument":doc.id, "position":position, "selections":selections
            }))?;
            preview::edits(s, &doc, edit, &selections, page, dispatched, preview::Ssr { parse_only })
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
    items: Vec<Diagnostic>,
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
            let related_information = message.related_information.filter(|_| related).map(|info| {
                info.into_iter()
                    .map(|entry| Related {
                        location: normalize_location(entry.location),
                        message: entry.message,
                    })
                    .collect()
            });
            items.push(Diagnostic {
                document_path: document_path.clone(),
                finding: Finding {
                    message: Message {
                        range: normalize_range(message.range),
                        message: message.message,
                    },
                    severity: level,
                    code: id,
                    source: message.source,
                    related_information,
                },
            });
        }
    }
    Ok(Diagnostics { errors, items })
}
