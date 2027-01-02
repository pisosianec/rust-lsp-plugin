//! Position, expression and batch queries share one implementation and one view.

use super::query::*;
use super::*;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize, JsonSchema)]
struct HoverInput {
    #[serde(flatten)]
    document: DocumentInput,
    position: Option<TextPosition>,
    /// Use instead of position to inspect an expression.
    range: Option<TextRange>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct AtPosition {
    #[serde(flatten)]
    target: DocumentPositionInput,
    #[serde(flatten)]
    page: Page,
}

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Method {
    Hover,
    Definitions,
    TypeDefinitions,
}

#[derive(Deserialize, JsonSchema)]
struct Item {
    method: Method,
    document_path: PathBuf,
    position: Option<TextPosition>,
    range: Option<TextRange>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct BatchInput {
    workspace_root: PathBuf,
    /// 1–32 items in execution order. Only hover accepts a range.
    items: Vec<Item>,
}

#[derive(Deserialize, JsonSchema)]
struct SymbolsInput {
    #[serde(flatten)]
    target: WorkspaceQueryInput,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct TreeInput {
    #[serde(flatten)]
    document: DocumentInput,
    #[serde(flatten)]
    page: Page,
}

impl Item {
    fn validate(&self) -> Result<(), ServerError> {
        checked_document_path(self.document_path.clone())?;
        match (&self.position, &self.range, self.method) {
            (Some(_), None, _) => Ok(()),
            (None, Some(r), Method::Hover) if to_lsp_position(r.start) < to_lsp_position(r.end) => {
                Ok(())
            }
            _ => Err(ServerError::invalid_input(
                "supply one position or, for hover, one nonempty range",
            )),
        }
    }

    fn run(self, s: &WorkspaceSession) -> Result<Value, WorkspaceSessionError> {
        let path = self.document_path;
        let page = self.page;
        if matches!(self.method, Method::Hover) {
            require(s, "hoverProvider")?;
            let hover = if let Some(range) = self.range {
                require(s, "experimental.hoverRange")?;
                extension(s, "viewFileText")?;
                let doc = s.text_document_identifier(&path)?;
                let text: String = s.typed_request("rust-analyzer/viewFileText", &doc)?;
                let range = to_lsp_range(range);
                byte_offset(&text, range.start)?;
                byte_offset(&text, range.end)?;
                s.typed_request(
                    "textDocument/hover",
                    json!({"textDocument":doc,"position":range}),
                )?
            } else {
                s.hover(
                    &path,
                    to_lsp_position(self.position.expect("validated point")),
                )?
            };
            let Some(mut hover) = hover.map(normalize_hover) else {
                return Ok(json!({"data":null}));
            };
            let (HoverContent::Markdown(body) | HoverContent::PlainText(body)) =
                &mut hover.contents;
            let (part, meta) = page.text(body)?;
            if part.len() != body.len() {
                *body = part.to_owned();
            }
            return Ok(complete(json!({"data":hover,"page":meta})));
        }
        let position = to_lsp_position(self.position.expect("validated point"));
        let locations = if matches!(self.method, Method::Definitions) {
            require(s, "definitionProvider")?;
            normalize_definitions(s.goto_definition(&path, position)?)
        } else {
            navigation::type_definitions(s, &path, position)?
        };
        page.locations(locations, std::convert::identity)
    }
}

fn complete(mut result: Value) -> Value {
    // Preserve the short legacy payload for complete results.
    if result["page"]["truncated"] == false && result["page"]["offset"] == 0 {
        result.as_object_mut().unwrap().remove("page");
    }
    result
}

impl RustAnalyzerMcpServer {
    async fn inspect(
        &self,
        target: AtPosition,
        method: Method,
        name: &'static str,
    ) -> Result<CallToolResult, ErrorData> {
        let AtPosition {
            target:
                DocumentPositionInput {
                    workspace_root,
                    document_path,
                    position,
                },
            page,
        } = target;
        let item = Item {
            method,
            document_path,
            position: Some(position),
            range: None,
            page,
        };
        item.validate()?;
        self.query(workspace_root, name, move |s| item.run(s)).await
    }
}

#[tool_router(router = inspect_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    #[tool(
        description = "Inspect a symbol at position or the type of an expression over range. Use one.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<Option<HoverSummary>>>(),
        annotations(
            title = "Hover",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn hover(&self, params: Parameters<HoverInput>) -> Result<CallToolResult, ErrorData> {
        let HoverInput {
            document,
            position,
            range,
            page,
        } = params.0;
        let item = Item {
            method: Method::Hover,
            document_path: document.document_path,
            position,
            range,
            page,
        };
        item.validate()?;
        self.query(document.workspace_root, "hover", move |s| item.run(s))
            .await
    }

    #[tool(
        description = "Resolve symbol definitions. Pass returned locations as loc to other tools.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<Vec<DocumentLocation>>>(),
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
        params: Parameters<AtPosition>,
    ) -> Result<CallToolResult, ErrorData> {
        self.inspect(params.0, Method::Definitions, "definitions")
            .await
    }

    #[tool(
        description = "Resolve declarations of the type at a position.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn type_definitions(
        &self,
        params: Parameters<AtPosition>,
    ) -> Result<CallToolResult, ErrorData> {
        self.inspect(params.0, Method::TypeDefinitions, "type_definitions")
            .await
    }

    #[tool(
        description = "Batch up to 32 hover, definitions and type_definitions requests in one workspace view. Results follow input order.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn batch(&self, params: Parameters<BatchInput>) -> Result<CallToolResult, ErrorData> {
        let BatchInput {
            workspace_root,
            items,
        } = params.0;
        if !(1..=32).contains(&items.len()) {
            return Err(ServerError::invalid_input("expected 1–32 batch items").into());
        }
        for item in &items {
            item.validate()?;
        }
        self.query(workspace_root, "batch", move |s| {
            let mut results = Vec::with_capacity(items.len());
            let mut bytes = 0;
            for item in items {
                let result = item.run(s)?;
                bytes += result.to_string().len();
                if bytes > 384 * 1024 {
                    return Err(invalid(
                        "batch exceeds 384 KiB, reduce item count or limits",
                    ));
                }
                results.push(result);
            }
            Ok(json!({"data":results}))
        })
        .await
    }

    #[tool(
        description = "Search symbols in a workspace.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<Vec<SymbolSummary>>>(),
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
        params: Parameters<SymbolsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let SymbolsInput { target, page } = params.0;
        self.query(target.workspace_root, "workspace_symbols", move |s| {
            require(s, "workspaceSymbolProvider")?;
            let (symbols, page) = page.items(normalize_workspace_symbols(
                s.workspace_symbols(target.query)?,
            ))?;
            Ok(json!({"data":symbols,"page":page}))
        })
        .await
    }

    #[tool(
        description = "Inspect a syntax tree in UTF-8 byte pages.",
        output_schema = rmcp::handler::server::tool::cached_schema_for_type::<Paged<SyntaxTreeSummary>>(),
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
        params: Parameters<TreeInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let TreeInput { document, page } = params.0;
        let path = checked_document_path(document.document_path)?;
        self.query(document.workspace_root, "view_syntax_tree", move |s| {
            extension(s, "viewSyntaxTree")?;
            let tree = s.view_syntax_tree(&path)?;
            let (part, page) = page.text(&tree)?;
            Ok(json!({"data":{"tree":part},"page":page}))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_selections_are_rejected_before_dispatch() {
        let point = TextPosition {
            line: 1,
            character: 2,
        };
        let mut item = Item {
            method: Method::Hover,
            document_path: std::env::current_dir().unwrap(),
            position: Some(point),
            range: None,
            page: Page::default(),
        };
        assert!(item.validate().is_ok());
        item.range = Some(TextRange {
            start: point,
            end: point,
        });
        assert!(item.validate().is_err());
        item.position = None;
        assert!(item.validate().is_err());
        item.range.as_mut().unwrap().end.character += 2;
        assert!(item.validate().is_ok());
        item.method = Method::TypeDefinitions;
        assert!(item.validate().is_err());
    }
}
