//! Position, expression and batch queries share one implementation and one view.

use super::query::*;
use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

type AtPosition = input::PagedInput<input::Point>;
type TreeInput = input::PagedInput<input::File>;
type HoverPage = Paged<Option<HoverSummary>>;
type Locations = Paged<Vec<DocumentLocation>>;

same_view!(Option<HoverSummary>, SyntaxTreeSummary);

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("oneOf" = [
    {"required":["position"]}, {"required":["range"]},
    input::located()
]))]
struct HoverInput {
    #[serde(flatten)]
    target: input::PagedInput<input::OptionalPoint>,
    /// Use instead of position to inspect an expression.
    #[serde(
        default,
        deserialize_with = "input::present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "TextRange")]
    range: Option<TextRange>,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Method {
    Hover,
    Definitions,
    TypeDefinitions,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false, "if" = {"required":["range"]},
    "then" = {"properties":{"method":{"const":Method::Hover}}} ))]
struct Item {
    method: Method,
    #[serde(flatten)]
    input: HoverInput,
}

#[derive(Deserialize, JsonSchema)]
struct BatchInput {
    /// 1–32 items in execution order. Only hover accepts a range.
    #[schemars(length(min = 1, max = 32))]
    items: Vec<Item>,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("anyOf" = [{"required":["query"]},{"required":["kind"]}]))]
struct SymbolsInput {
    /// Name or fragment. A trailing ! selects macros.
    query: Option<String>,
    kind: Option<symbols::Filter>,
    #[serde(flatten)]
    page: Page,
}

enum Selection {
    Point(TextPosition),
    Expression(TextRange),
}

impl HoverInput {
    fn resolve(self, root: &Path) -> Result<(PathBuf, Selection, Page), ServerError> {
        let (path, position) = self.target.target.optional(root)?;
        let selection = match (position, self.range) {
            (Some(point), None) => Selection::Point(point),
            (None, Some(range)) if range.start < range.end => Selection::Expression(range),
            _ => {
                return Err(ServerError::invalid_input(
                    "supply one position or, for hover, one nonempty range",
                ));
            }
        };
        Ok((path, selection, self.target.page))
    }
}

enum Inspection {
    Hover(Selection),
    Definitions(TextPosition),
    TypeDefinitions(TextPosition),
}

struct Query {
    path: PathBuf,
    page: Page,
    inspection: Inspection,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum InspectionResult<L = DocumentLocation> {
    Hover(HoverPage),
    Locations(Paged<Vec<L>>),
}

#[derive(Serialize, JsonSchema)]
struct Batch<T> {
    data: Vec<T>,
}

impl Compact for Batch<InspectionResult> {
    type Output = Batch<InspectionResult<String>>;

    fn compact(self, view: &View) -> Self::Output {
        Batch {
            data: self
                .data
                .into_iter()
                .map(|item| match item {
                    InspectionResult::Hover(hover) => InspectionResult::Hover(hover.compact(view)),
                    InspectionResult::Locations(locations) => {
                        InspectionResult::Locations(locations.compact(view))
                    }
                })
                .collect(),
        }
    }
}

impl Item {
    fn resolve(self, root: &Path) -> Result<Query, ServerError> {
        let (path, selection, page) = self.input.resolve(root)?;
        let inspection = match (self.method, selection) {
            (Method::Hover, selection) => Inspection::Hover(selection),
            (Method::Definitions, Selection::Point(at)) => Inspection::Definitions(at),
            (Method::TypeDefinitions, Selection::Point(at)) => Inspection::TypeDefinitions(at),
            (_, Selection::Expression(_)) => {
                return Err(ServerError::invalid_input("only hover accepts a range"));
            }
        };
        Ok(Query {
            path,
            page,
            inspection,
        })
    }
}

fn hover_page(
    s: &WorkspaceSession,
    path: &Path,
    selection: Selection,
    page: Page,
) -> Result<HoverPage, WorkspaceSessionError> {
    require(s, "hoverProvider")?;
    let hover = match selection {
        Selection::Expression(range) => {
            require(s, "experimental.hoverRange")?;
            extension(s, "viewFileText")?;
            let doc = s.text_document_identifier(path)?;
            let text: String = s.typed_request("rust-analyzer/viewFileText", &doc)?;
            let range = to_lsp_range(range);
            byte_offset(&text, range.start)?;
            byte_offset(&text, range.end)?;
            s.typed_request(
                "textDocument/hover",
                json!({"textDocument":doc,"position":range}),
            )?
        }
        Selection::Point(point) => s.hover(path, to_lsp_position(point))?,
    };
    let Some(mut hover) = hover.map(normalize_hover) else {
        return Ok(Paged {
            data: None,
            page: None,
        });
    };
    let (HoverContent::Markdown(body) | HoverContent::PlainText(body)) = &mut hover.contents;
    let (part, meta) = page.text(body)?;
    if part.len() != body.len() {
        *body = part.to_owned();
    }
    // Even full responses omit the page for an unsliced hover.
    Ok(Paged {
        data: Some(hover),
        page: (meta.truncated || meta.offset != 0).then_some(meta),
    })
}

fn definitions(
    s: &WorkspaceSession,
    path: &Path,
    at: TextPosition,
    page: Page,
) -> Result<Locations, WorkspaceSessionError> {
    require(s, "definitionProvider")?;
    page.locations(normalize_definitions(
        s.goto_definition(path, to_lsp_position(at))?,
    ))
}

fn type_definitions(
    s: &WorkspaceSession,
    path: &Path,
    at: TextPosition,
    page: Page,
) -> Result<Locations, WorkspaceSessionError> {
    page.locations(navigation::type_definitions(s, path, to_lsp_position(at))?)
}

impl Query {
    fn run(self, s: &WorkspaceSession) -> Result<InspectionResult, WorkspaceSessionError> {
        let Self {
            path,
            page,
            inspection,
        } = self;
        Ok(match inspection {
            Inspection::Hover(selection) => {
                InspectionResult::Hover(hover_page(s, &path, selection, page)?)
            }
            Inspection::Definitions(at) => {
                InspectionResult::Locations(definitions(s, &path, at, page)?)
            }
            Inspection::TypeDefinitions(at) => {
                InspectionResult::Locations(type_definitions(s, &path, at, page)?)
            }
        })
    }
}

#[tool_router(router = inspect_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    #[tool(
        output_schema = output_schema::<HoverPage>(),
        description = "Inspect a symbol at position or the type of an expression over range. Use one.",
        annotations(title = "Hover")
    )]
    async fn hover(
        &self,
        params: Parameters<input::Request<HoverInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        let (path, selection, page) = input.resolve(&root)?;
        self.query(root, ToolId::Hover, move |s| {
            hover_page(s, &path, selection, page)
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<Locations>(),
        description = "Resolve symbol definitions. Pass returned locations as loc to other tools.",
        annotations(title = "Definitions")
    )]
    async fn definitions(
        &self,
        params: Parameters<input::Request<AtPosition>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        let (path, at) = input.target.resolve(&root)?;
        self.query(root, ToolId::Definitions, move |s| {
            definitions(s, &path, at, input.page)
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<Locations>(),
        description = "Resolve declarations of the type at a position."
    )]
    async fn type_definitions(
        &self,
        params: Parameters<input::Request<AtPosition>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        let (path, at) = input.target.resolve(&root)?;
        self.query(root, ToolId::TypeDefinitions, move |s| {
            type_definitions(s, &path, at, input.page)
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<Batch<InspectionResult>>(),
        description = "Batch up to 32 hover, definitions and type_definitions requests in one workspace view. Results follow input order."
    )]
    async fn batch(
        &self,
        params: Parameters<input::Request<BatchInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, batch) = params.0.split()?;
        if !(1..=32).contains(&batch.items.len()) {
            return Err(ServerError::invalid_input("expected 1–32 batch items").into());
        }
        let items = batch
            .items
            .into_iter()
            .map(|item| item.resolve(&root))
            .collect::<Result<Vec<_>, _>>()?;
        self.query(root, ToolId::Batch, move |s| {
            let mut results = Vec::with_capacity(items.len());
            let mut bytes = 0;
            for item in items {
                let result = item.run(s)?;
                bytes += serde_json::to_vec(&result)
                    .map_err(|_| protocol("invalid batch item"))?
                    .len();
                if bytes > ToolId::Batch.response_budget() {
                    return Err(invalid(
                        "batch exceeds 384 KiB, reduce item count or limits",
                    ));
                }
                results.push(result);
            }
            Ok(Batch { data: results })
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<symbols::Listing<Vec<symbols::Hit<SymbolSummary>>>>(),
        description = "Search workspace names, including macros. Use kind=macro alone to discover macros or add a query to narrow the list. Reuse loc in read_symbol.",
        annotations(title = "Workspace Symbols")
    )]
    async fn workspace_symbols(
        &self,
        params: Parameters<input::Request<SymbolsInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        if input.query.is_none() && input.kind.is_none() {
            return Err(ServerError::invalid_input("provide query or kind").into());
        }
        self.query(root, ToolId::WorkspaceSymbols, move |s| {
            require(s, "workspaceSymbolProvider")?;
            symbols::search(
                s,
                input.query.as_deref().unwrap_or_default(),
                input.kind,
                input.page,
            )
        })
        .await
    }

    #[tool(
        output_schema = output_schema::<Paged<SyntaxTreeSummary>>(),
        description = "Inspect a syntax tree in UTF-8 byte pages.",
        annotations(title = "Syntax Tree")
    )]
    async fn view_syntax_tree(
        &self,
        params: Parameters<input::Request<TreeInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input) = params.0.split()?;
        let path = input.target.resolve(&root)?;
        self.query(root, ToolId::ViewSyntaxTree, move |s| {
            extension(s, "viewSyntaxTree")?;
            let tree = s.view_syntax_tree(&path)?;
            let (part, page) = input.page.text(&tree)?;
            Ok(Paged::new(
                SyntaxTreeSummary {
                    tree: part.to_owned(),
                },
                page,
            ))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_selections_are_rejected_before_dispatch() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let resolve = |args| serde_json::from_value::<Item>(args).unwrap().resolve(root);
        assert!(resolve(json!({"method":"hover", "loc":"lib.rs>1:2"})).is_ok());
        assert!(resolve(json!({"method":"hover", "loc":"lib.rs>1:2", "range":"1:2-1:4"})).is_err());
        assert!(resolve(json!({"method":"hover", "loc":"lib.rs", "range":"1:2-1:2"})).is_err());
        assert!(resolve(json!({"method":"hover", "loc":"lib.rs", "range":"1:2-1:4"})).is_ok());
        assert!(
            resolve(json!({"method":"type_definitions", "loc":"lib.rs", "range":"1:2-1:4"}))
                .is_err()
        );
    }
}
