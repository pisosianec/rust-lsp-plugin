//! Read-only rust-analyzer extensions and compact navigation results.

mod graph;
mod references;

use super::query::*;
use super::*;
use crate::lsp_client::ExpandedMacro;
use crate::lsp_client::rust_analyzer::RunnableKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write;

type PositionPage = input::PagedInput<input::Point>;

#[derive(Deserialize, JsonSchema)]
struct MacroInput {
    #[serde(flatten)]
    at: PositionPage,
    /// Literal substring. Matching lines include their zero-based expansion line numbers.
    search: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct ReferencesInput {
    #[serde(flatten)]
    at: PositionPage,
    /// Include enclosing symbols and source excerpts instead of plain ranges.
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize, JsonSchema)]
struct StatusInput {
    #[serde(flatten)]
    target: input::OptionalFile,
    /// Include complete configuration, environment and dependency details.
    #[serde(default)]
    full: bool,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct GraphInput {
    /// Include crates outside the workspace.
    #[serde(default)]
    full: bool,
    #[serde(default)]
    format: GraphFormat,
    #[serde(flatten)]
    page: Page,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum GraphFormat {
    #[default]
    Compact,
    Dot,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum CrateGraph {
    Crates(Vec<graph::Crate>),
    Dot(String),
}

#[derive(Serialize, JsonSchema)]
struct Ir {
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct Expansion {
    name: String,
    expansion: String,
    total_lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_lines: Option<usize>,
}

same_view!(Option<Expansion>, CrateGraph, Ir, AnalyzerStatusSummary);

#[derive(Serialize, JsonSchema)]
struct RelatedTests<T> {
    #[serde(flatten)]
    tests: Paged<Vec<T>>,
    incomplete: bool,
}

// Never expose runnable commands, arguments, working directories or environments.
#[derive(Serialize, JsonSchema)]
struct TestSummary {
    label: String,
    kind: RunnableKind,
}

#[derive(Serialize, JsonSchema)]
struct RelatedTest {
    #[serde(flatten)]
    summary: TestSummary,
    location: Option<DocumentLocation>,
}

#[derive(Serialize, JsonSchema)]
struct CompactTest {
    #[serde(flatten)]
    summary: TestSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    loc: Option<String>,
}

impl Compact for RelatedTests<RelatedTest> {
    type Output = RelatedTests<CompactTest>;

    fn compact(self, view: &View) -> Self::Output {
        RelatedTests {
            tests: self.tests.map_compact(|tests| {
                tests
                    .into_iter()
                    .map(|test| CompactTest {
                        summary: test.summary,
                        loc: test.location.map(|location| view.loc(&location)),
                    })
                    .collect()
            }),
            incomplete: self.incomplete,
        }
    }
}

#[tool_router(router = extensions_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    async fn query_position<T, F>(
        &self,
        workspace_root: PathBuf,
        op: ToolId,
        at: PositionPage,
        f: F,
    ) -> Result<CallToolResult, ErrorData>
    where
        T: Compact + Send + 'static,
        F: FnOnce(&WorkspaceSession, &Path, Position, Page) -> Result<T, WorkspaceSessionError>
            + Send
            + 'static,
    {
        let (path, position) = at.target.resolve(&workspace_root)?;
        self.query(workspace_root, op, move |session| {
            f(session, &path, to_lsp_position(position), at.page)
        })
        .await
    }

    #[tool(
        description = "Expand a macro at its call site or search its expansion. Page by UTF-8 bytes.",
        output_schema = output_schema::<Paged<Option<Expansion>>>()
    )]
    async fn expand_macro(
        &self,
        params: Parameters<input::Request<MacroInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        if input
            .search
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.contains(['\r', '\n']))
        {
            return Err(ServerError::invalid_input("search must be a nonempty single line").into());
        }
        self.query_position(
            workspace_root,
            ToolId::ExpandMacro,
            input.at,
            move |s, path, pos, page| {
                extension(s, "expandMacro")?;
                let Some(expanded) = s.expand_macro(path, pos)? else {
                    return Ok(Paged {
                        data: None,
                        page: None,
                    });
                };
                expansion_page(expanded, input.search.as_deref(), page)
            },
        )
        .await
    }

    #[tool(
        description = "Find focused tests for a changed Rust symbol before choosing filters. Static candidates only. Also check indirect and generated coverage. Runs no tests.",
        output_schema = output_schema::<RelatedTests<RelatedTest>>()
    )]
    async fn related_tests(
        &self,
        params: Parameters<input::Request<PositionPage>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        self.query_position(
            workspace_root,
            ToolId::RelatedTests,
            input,
            |s, path, pos, page| {
                extension(s, "relatedTests")?;
                let tests = s
                    .related_tests(path, pos)?
                    .into_iter()
                    .map(|test| {
                        let runnable = test.runnable;
                        let location = runnable.location.map(|link| DocumentLocation {
                            document_path: uri_to_path(&link.target_uri),
                            range: normalize_range(link.target_selection_range),
                        });
                        RelatedTest {
                            summary: TestSummary {
                                label: runnable.label,
                                kind: runnable.kind,
                            },
                            location,
                        }
                    })
                    .collect();
                let (tests, page) = page.items(tests)?;
                Ok(RelatedTests {
                    tests: Paged::new(tests, page),
                    incomplete: true,
                })
            },
        )
        .await
    }

    #[tool(
        description = "Read crate dependencies by ID, or request DOT. Page by crates or UTF-8 bytes for DOT.",
        output_schema = output_schema::<Paged<CrateGraph>>()
    )]
    async fn view_crate_graph(
        &self,
        params: Parameters<input::Request<GraphInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        self.query(workspace_root, ToolId::ViewCrateGraph, move |s| {
            extension(s, "viewCrateGraph")?;
            let dot: String =
                s.typed_request("rust-analyzer/viewCrateGraph", json!({"full":input.full}))?;
            match input.format {
                GraphFormat::Compact => {
                    let (crates, page) = input.page.items(graph::parse(&dot)?)?;
                    Ok(Paged::new(CrateGraph::Crates(crates), page))
                }
                GraphFormat::Dot => {
                    let (dot, page) = input.page.text(&dot)?;
                    Ok(Paged::new(CrateGraph::Dot(dot.to_owned()), page))
                }
            }
        })
        .await
    }

    #[tool(
        description = "Read rust-analyzer HIR at a position. Page by UTF-8 bytes.",
        output_schema = output_schema::<Paged<Ir>>()
    )]
    async fn view_hir(
        &self,
        params: Parameters<input::Request<PositionPage>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        self.query_position(
            workspace_root,
            ToolId::ViewHir,
            input,
            |s, path, pos, page| {
                extension(s, "viewHir")?;
                ir_page(s.view_hir(path, pos)?, page)
            },
        )
        .await
    }

    #[tool(
        description = "Read rust-analyzer MIR at a position. Page by UTF-8 bytes.",
        output_schema = output_schema::<Paged<Ir>>()
    )]
    async fn view_mir(
        &self,
        params: Parameters<input::Request<PositionPage>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        self.query_position(
            workspace_root,
            ToolId::ViewMir,
            input,
            |s, path, pos, page| {
                extension(s, "viewMir")?;
                ir_page(s.view_mir(path, pos)?, page)
            },
        )
        .await
    }

    #[tool(
        description = "List uses and declaration by file. compact=true adds source excerpts. For callers and callees use call_hierarchy.",
        output_schema = output_schema::<Paged<references::References>>(),
        annotations(title = "References")
    )]
    async fn references(
        &self,
        params: Parameters<input::Request<ReferencesInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        self.query_position(
            workspace_root,
            ToolId::References,
            input.at,
            move |s, path, pos, page| {
                require(s, "referencesProvider")?;
                let locations = s.references(path, pos, true)?.unwrap_or_default();
                references::render(s, locations, page, input.compact)
            },
        )
        .await
    }

    #[tool(
        description = "Read workspace or document status. Use full for detailed settings. Page by UTF-8 bytes.",
        output_schema = output_schema::<Paged<AnalyzerStatusSummary>>(),
        annotations(title = "Analyzer Status")
    )]
    async fn analyzer_status(
        &self,
        params: Parameters<input::Request<StatusInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (workspace_root, input) = params.0.split()?;
        let path = input.target.optional(&workspace_root)?;
        self.query(workspace_root, ToolId::AnalyzerStatus, move |s| {
            extension(s, "analyzerStatus")?;
            let mut status = s.analyzer_status(path.as_ref())?;
            if !input.full {
                status = compact_status(&status);
            }
            let mut page = input.page;
            if input.full && page.limit.is_none() {
                page.limit = Some(64 * 1024);
            }
            let (status, page) = page.text(&status)?;
            Ok(Paged::new(
                AnalyzerStatusSummary {
                    status: status.to_owned(),
                },
                page,
            ))
        })
        .await
    }
}

fn ir_page(text: String, page: Page) -> Result<Paged<Ir>, WorkspaceSessionError> {
    let (text, page) = page.text(&text)?;
    Ok(Paged::new(
        Ir {
            text: text.to_owned(),
        },
        page,
    ))
}

fn expansion_page(
    expanded: ExpandedMacro,
    search: Option<&str>,
    page: Page,
) -> Result<Paged<Option<Expansion>>, WorkspaceSessionError> {
    let ExpandedMacro { name, expansion } = expanded;
    let total_lines = expansion.lines().count();
    let mut matches = String::new();
    let text = if let Some(needle) = search {
        for (line, text) in expansion.lines().enumerate() {
            if text.contains(needle) {
                writeln!(&mut matches, "{line}: {text}").unwrap();
            }
        }
        &matches
    } else {
        &expansion
    };
    let (text, page) = page.text(text)?;
    let data = Expansion {
        name,
        expansion: text.to_owned(),
        total_lines,
        matched_lines: search.map(|_| matches.lines().count()),
    };
    Ok(Paged::new(Some(data), page))
}

fn compact_status(status: &str) -> String {
    let mut summary = String::new();
    for line in status.lines() {
        let field = line.trim();
        if field == "Configuration:" {
            break;
        }
        if let Some(env) = field.strip_prefix("Env:") {
            // rust-analyzer 1.100 prints a Debug map. Keep only the build-script output directory.
            if let Some(entries) = env
                .trim()
                .strip_prefix("Env { entries: ")
                .and_then(|s| s.strip_suffix(" }"))
                && let Ok(map) = serde_json::from_str::<Value>(entries)
                && let Some(out) = map["OUT_DIR"].as_str()
            {
                writeln!(&mut summary, "    OUT_DIR: {out:?}").unwrap();
            }
        } else if !field.starts_with("Potential cfgs:") && !field.starts_with("Dependencies:") {
            writeln!(&mut summary, "{line}").unwrap();
        }
    }
    summary.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn related_tests_keep_locationless_candidates_in_both_views() {
        let result = RelatedTests {
            tests: Paged {
                data: vec![RelatedTest {
                    summary: TestSummary {
                        label: "case".into(),
                        kind: RunnableKind::Cargo,
                    },
                    location: None,
                }],
                page: None,
            },
            incomplete: true,
        };
        assert_eq!(
            json!(result),
            json!({
                "data":[{"label":"case","kind":"cargo","location":null}], "incomplete":true
            })
        );
        assert_eq!(
            json!(result.compact(&View::default())),
            json!({
                "data":[{"label":"case","kind":"cargo"}], "incomplete":true
            })
        );
    }

    #[test]
    fn compact_status_keeps_active_settings_and_hides_debug_dumps() {
        let status = r#"Workspaces:
Loaded 1 packages across 1 workspace.
Analysis:
Crates for file 3:
Crate: fixture
    Enabled cfgs: CfgOptions(["feature=test"])
    Potential cfgs: None
    Env: Env { entries: {"OTHER": "unrelated", "OUT_DIR": "C:\\out"} }
    Origin: Local
    Dependencies: core
Version:
1.100.1
Configuration:
Config { ... }"#;
        let short = compact_status(status);
        for kept in [
            "Loaded 1",
            "Crate: fixture",
            "feature=test",
            "OUT_DIR",
            r"C:\\out",
            "1.100.1",
        ] {
            assert!(short.contains(kept));
        }
        for removed in [
            "Config",
            "Env:",
            "OTHER",
            "unrelated",
            "Potential cfgs",
            "Dependencies",
        ] {
            assert!(!short.contains(removed));
        }
        assert_eq!(compact_status("No workspaces"), "No workspaces");
        assert_eq!(compact_status("Env: unknown data"), "");
    }

    #[test]
    fn search_pages_preserve_original_line_numbers_and_utf8() {
        let expand = |search, offset, limit| {
            expansion_page(
                ExpandedMacro {
                    name: "m!".into(),
                    expansion: "first\r\nβeta\r\nx\r\nβ".into(),
                },
                search,
                Page { offset, limit },
            )
            .unwrap()
        };
        let first = expand(Some("β"), 0, Some(4));
        let data = first.data.unwrap();
        assert_eq!(data.expansion, "1: ");
        assert_eq!(data.total_lines, 4);
        assert_eq!(data.matched_lines, Some(2));
        assert_eq!(first.page.unwrap().next_offset, Some(3));
        assert_eq!(
            expand(Some("β"), 3, None).data.unwrap().expansion,
            "βeta\n3: β\n"
        );
        assert_eq!(
            expand(Some("absent"), 0, None).data.unwrap().matched_lines,
            Some(0)
        );
        let full = expand(None, 0, None).data.unwrap();
        assert_eq!(full.expansion, "first\r\nβeta\r\nx\r\nβ");
        assert_eq!(full.matched_lines, None);
    }

    #[test]
    fn expansion_larger_than_the_maximum_returns_a_continuation() {
        let expanded = ExpandedMacro {
            name: "large!".into(),
            expansion: "🦀".repeat(50_000),
        };
        let response = expansion_page(
            expanded,
            None,
            Page {
                offset: 0,
                limit: Some(usize::MAX),
            },
        )
        .unwrap();
        let text = response.data.unwrap().expansion;
        let page = response.page.unwrap();
        assert_eq!(text.len(), 64 * 1024);
        assert_eq!(page.next_offset, Some(text.len()));
        assert_eq!(page.total, 200_000);
        assert!(page.truncated);
    }
}
