//! Read-only rust-analyzer extensions and compact navigation results.

mod graph;
mod references;

use super::query::*;
use super::*;
use crate::lsp_client::ExpandedMacro;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write;

#[derive(Deserialize, JsonSchema)]
struct PositionPage {
    #[serde(flatten)]
    target: DocumentPositionInput,
    #[serde(flatten)]
    page: Page,
}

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
    /// Group by file with positions, enclosing symbols and source excerpts.
    #[serde(default)]
    compact: bool,
}

#[derive(Deserialize, JsonSchema)]
struct StatusInput {
    #[serde(flatten)]
    target: AnalyzerStatusInput,
    /// Include complete configuration, environment and dependency details.
    #[serde(default)]
    full: bool,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct GraphInput {
    workspace_root: PathBuf,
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

#[tool_router(router = extensions_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    async fn query_position<F>(
        &self,
        op: &'static str,
        at: PositionPage,
        f: F,
    ) -> Result<CallToolResult, ErrorData>
    where
        F: FnOnce(&WorkspaceSession, &Path, Position, Page) -> Result<Value, WorkspaceSessionError>
            + Send
            + 'static,
    {
        let path = checked_document_path(at.target.document_path)?;
        let position = to_lsp_position(at.target.position);
        self.query(at.target.workspace_root, op, move |session| {
            f(session, &path, position, at.page)
        })
        .await
    }

    #[tool(
        description = "Expand a macro at its call site or search its expansion. Page by UTF-8 bytes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn expand_macro(
        &self,
        Parameters(input): Parameters<MacroInput>,
    ) -> Result<CallToolResult, ErrorData> {
        if input
            .search
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.contains(['\r', '\n']))
        {
            return Err(ServerError::invalid_input("search must be a nonempty single line").into());
        }
        self.query_position("expand_macro", input.at, move |s, path, pos, page| {
            extension(s, "expandMacro")?;
            let Some(expanded) = s.expand_macro(path, pos)? else {
                return Ok(json!({"data": null}));
            };
            expansion_page(expanded, input.search.as_deref(), page)
        })
        .await
    }

    #[tool(
        description = "Find focused tests for a changed Rust symbol before choosing filters. Static candidates only. Also check indirect and generated coverage. Runs no tests.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn related_tests(
        &self,
        Parameters(input): Parameters<PositionPage>,
    ) -> Result<CallToolResult, ErrorData> {
        self.query_position("related_tests", input, |s, path, pos, page| {
            extension(s, "relatedTests")?;
            let tests = s
                .related_tests(path, pos)?
                .into_iter()
                .map(|test| {
                    let runnable = test.runnable;
                    // Never expose commands, arguments, working directories or environments.
                    let location = runnable.location.map(|link| DocumentLocation {
                        document_path: uri_to_path(&link.target_uri),
                        range: normalize_range(link.target_selection_range),
                    });
                    json!({"label":runnable.label, "kind":runnable.kind, "location":location})
                })
                .collect();
            let (tests, page) = page.items(tests)?;
            Ok(json!({"data":tests, "page":page, "incomplete":true}))
        })
        .await
    }

    #[tool(
        description = "Read crate dependencies by ID, or request DOT. Page by crates or UTF-8 bytes for DOT.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn view_crate_graph(
        &self,
        Parameters(input): Parameters<GraphInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.query(input.workspace_root, "view_crate_graph", move |s| {
            extension(s, "viewCrateGraph")?;
            let dot: String =
                s.typed_request("rust-analyzer/viewCrateGraph", json!({"full":input.full}))?;
            match input.format {
                GraphFormat::Compact => {
                    let (crates, page) = input.page.items(graph::parse(&dot)?)?;
                    Ok(json!({"data":{"crates":crates}, "page":page}))
                }
                GraphFormat::Dot => {
                    let (dot, page) = input.page.text(&dot)?;
                    Ok(json!({"data":{"dot":dot}, "page":page}))
                }
            }
        })
        .await
    }

    #[tool(
        description = "Read rust-analyzer HIR at a position. Page by UTF-8 bytes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn view_hir(
        &self,
        Parameters(input): Parameters<PositionPage>,
    ) -> Result<CallToolResult, ErrorData> {
        self.query_position("view_hir", input, |s, path, pos, page| {
            extension(s, "viewHir")?;
            ir_page(s.view_hir(path, pos)?, page)
        })
        .await
    }

    #[tool(
        description = "Read rust-analyzer MIR at a position. Page by UTF-8 bytes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn view_mir(
        &self,
        Parameters(input): Parameters<PositionPage>,
    ) -> Result<CallToolResult, ErrorData> {
        self.query_position("view_mir", input, |s, path, pos, page| {
            extension(s, "viewMir")?;
            ir_page(s.view_mir(path, pos)?, page)
        })
        .await
    }

    #[tool(
        description = "List all uses and the declaration. Compact groups by file with source lines. For direct callers and callees use call_hierarchy.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<Vec<references::Reference>>>(),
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
        Parameters(input): Parameters<ReferencesInput>,
    ) -> Result<CallToolResult, ErrorData> {
        self.query_position("references", input.at, move |s, path, pos, page| {
            require(s, "referencesProvider")?;
            let locations = s.references(path, pos, true)?.unwrap_or_default();
            references::render(s, locations, page, input.compact)
        })
        .await
    }

    #[tool(
        description = "Read workspace or document status. Use full for detailed settings. Page by UTF-8 bytes.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<AnalyzerStatusSummary>>(),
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
        Parameters(input): Parameters<StatusInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let path = input
            .target
            .document_path
            .map(checked_document_path)
            .transpose()?;
        self.query(input.target.workspace_root, "analyzer_status", move |s| {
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
            Ok(json!({"data":{"status":status}, "page":page}))
        })
        .await
    }
}

fn ir_page(text: String, page: Page) -> Result<Value, WorkspaceSessionError> {
    let (text, page) = page.text(&text)?;
    Ok(json!({"data":{"text":text}, "page":page}))
}

fn expansion_page(
    expanded: ExpandedMacro,
    search: Option<&str>,
    page: Page,
) -> Result<Value, WorkspaceSessionError> {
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
    let mut data = json!({"name":name, "expansion":text, "total_lines":total_lines});
    if search.is_some() {
        data["matched_lines"] = json!(matches.lines().count());
    }
    Ok(json!({"data":data, "page":page}))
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
        assert_eq!(first["data"]["expansion"], "1: ");
        assert_eq!(first["data"]["total_lines"], 4);
        assert_eq!(first["data"]["matched_lines"], 2);
        assert_eq!(first["page"]["next_offset"], 3);
        assert_eq!(
            expand(Some("β"), 3, None)["data"]["expansion"],
            "βeta\n3: β\n"
        );
        assert_eq!(expand(Some("absent"), 0, None)["data"]["matched_lines"], 0);
        assert_eq!(
            expand(None, 0, None)["data"]["expansion"],
            "first\r\nβeta\r\nx\r\nβ"
        );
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
        let text = response["data"]["expansion"].as_str().unwrap();
        assert_eq!(text.len(), 64 * 1024);
        assert_eq!(response["page"]["next_offset"], text.len());
        assert_eq!(response["page"]["total"], 200_000);
        assert_eq!(response["page"]["truncated"], true);
    }
}
