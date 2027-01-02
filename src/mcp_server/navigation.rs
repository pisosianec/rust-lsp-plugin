//! Read-only navigation. Keep compound requests on a single workspace view.

mod implementations;
mod source;
#[cfg(test)]
mod tests;

use super::query::*;
use super::*;
use lsp_types::{
    CallHierarchyIncomingCallsParams, CallHierarchyItem, CallHierarchyOutgoingCallsParams,
    CallHierarchyPrepareParams, DocumentSymbol, DocumentSymbolResponse, GotoDefinitionParams,
    TextDocumentPositionParams, request,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

type ResultOf<T> = Result<T, WorkspaceSessionError>;

#[derive(Deserialize, JsonSchema)]
struct ImplementationsInput {
    #[serde(flatten)]
    target: DocumentPositionInput,
    #[serde(default)]
    mode: implementations::Mode,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct SymbolsInput {
    #[serde(flatten)]
    document: DocumentInput,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
struct SourceInput {
    #[serde(flatten)]
    document: DocumentInput,
    /// Exact document_symbols name. Add position if the name is ambiguous.
    symbol: Option<String>,
    /// Point on the declaration name or location.range from document_symbols.
    position: Option<TextPosition>,
    /// Copy data.revision when continuing a page.
    revision: Option<String>,
    #[serde(flatten)]
    page: Page,
}

#[derive(
    Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Incoming,
    Outgoing,
    #[default]
    Both,
}

#[derive(Deserialize, JsonSchema)]
struct CallsInput {
    #[serde(flatten)]
    target: DocumentPositionInput,
    #[serde(default)]
    direction: Direction,
    #[serde(flatten)]
    page: Page,
}

#[tool_router(router = navigation_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    #[tool(
        description = "Find implementations. Fast uses LSP. Extended also checks local trait and type impls in referenced files. See limitations.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn implementations(
        &self,
        params: Parameters<ImplementationsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let ImplementationsInput { target, mode, page } = params.0;
        let path = checked_document_path(target.document_path)?;
        let position = to_lsp_position(target.position);
        self.query(target.workspace_root, "implementations", move |s| {
            implementations::find(s, &path, position, mode, page)
        })
        .await
    }

    #[tool(
        description = "Outline one file. Pass location.range as position to read_symbol for a declaration, or call_hierarchy for calls.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn document_symbols(
        &self,
        params: Parameters<SymbolsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let SymbolsInput { document, page } = params.0;
        let path = checked_document_path(document.document_path)?;
        self.query(document.workspace_root, "document_symbols", move |s| {
            let (data, page) = page.items(document_symbols(s, &path)?)?;
            Ok(json!({ "data": data, "page": page }))
        })
        .await
    }

    #[tool(
        description = "Read one Rust declaration with attached comments and attributes by symbol or position. Continue with page.next_offset and data.revision. Limit is in UTF-8 bytes (4096 default, 8192 max).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_symbol(
        &self,
        params: Parameters<SourceInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let SourceInput {
            document,
            symbol,
            position,
            revision,
            page,
        } = params.0;
        let path = checked_document_path(document.document_path)?;
        self.query(document.workspace_root, "read_symbol", move |s| {
            source::read(
                s,
                &path,
                symbol.as_deref(),
                position.map(to_lsp_position),
                revision.as_deref(),
                page,
            )
        })
        .await
    }

    #[tool(
        description = "Trace a function's direct callers (incoming) or callees (outgoing). Use references for non-call uses. Sites in from_ranges belong to the caller.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn call_hierarchy(
        &self,
        params: Parameters<CallsInput>,
    ) -> Result<CallToolResult, ErrorData> {
        let CallsInput {
            target,
            direction,
            page,
        } = params.0;
        let path = checked_document_path(target.document_path)?;
        let position = to_lsp_position(target.position);
        self.query(target.workspace_root, "call_hierarchy", move |s| {
            calls(s, &path, position, direction, page)
        })
        .await
    }
}

fn goto_params(
    s: &WorkspaceSession,
    path: &Path,
    position: Position,
) -> ResultOf<GotoDefinitionParams> {
    Ok(GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams::new(
            s.text_document_identifier(path)?,
            position,
        ),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    })
}

pub(super) fn type_definitions(
    s: &WorkspaceSession,
    path: &Path,
    position: Position,
) -> ResultOf<Vec<DocumentLocation>> {
    require(s, "typeDefinitionProvider")?;
    let response =
        s.request_typed::<request::GotoTypeDefinition>(goto_params(s, path, position)?)?;
    Ok(normalize_definitions(response))
}

#[derive(Serialize)]
pub(super) struct OutlineSymbol {
    pub(super) name: String,
    kind: String,
    location: DocumentLocation,
    pub(super) range: TextRange,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<usize>,
}

pub(super) fn document_symbols(s: &WorkspaceSession, path: &Path) -> ResultOf<Vec<OutlineSymbol>> {
    require(s, "documentSymbolProvider")?;
    Ok(outline(path, s.document_symbols(path)?))
}

fn outline(path: &Path, response: Option<DocumentSymbolResponse>) -> Vec<OutlineSymbol> {
    match response {
        None => Vec::new(),
        Some(DocumentSymbolResponse::Flat(symbols)) => symbols
            .into_iter()
            .map(|symbol| {
                let location = normalize_location(symbol.location);
                OutlineSymbol {
                    name: symbol.name,
                    kind: symbol_kind_name(symbol.kind),
                    range: location.range.clone(),
                    location,
                    container_name: symbol.container_name,
                    detail: None,
                    depth: None,
                }
            })
            .collect(),
        Some(DocumentSymbolResponse::Nested(symbols)) => {
            let mut out = Vec::new();
            append_symbols(&mut out, path, symbols, None, 0);
            out
        }
    }
}

fn append_symbols(
    out: &mut Vec<OutlineSymbol>,
    path: &Path,
    symbols: Vec<DocumentSymbol>,
    container: Option<&str>,
    depth: usize,
) {
    for symbol in symbols {
        out.push(OutlineSymbol {
            name: symbol.name.clone(),
            kind: symbol_kind_name(symbol.kind),
            location: DocumentLocation {
                document_path: path.to_owned(),
                range: normalize_range(symbol.selection_range),
            },
            range: normalize_range(symbol.range),
            container_name: container.map(str::to_owned),
            detail: symbol.detail,
            depth: Some(depth),
        });
        if let Some(children) = symbol.children {
            append_symbols(out, path, children, Some(&symbol.name), depth + 1);
        }
    }
}

pub(super) fn location_key(location: &DocumentLocation) -> (&Path, Position, Position) {
    (
        &location.document_path,
        to_lsp_position(location.range.start),
        to_lsp_position(location.range.end),
    )
}

fn call_symbol(item: &CallHierarchyItem) -> SymbolSummary {
    SymbolSummary {
        name: item.name.clone(),
        kind: symbol_kind_name(item.kind),
        container_name: None,
        location: DocumentLocation {
            document_path: uri_to_path(&item.uri),
            range: normalize_range(item.selection_range),
        },
    }
}

#[derive(Serialize)]
struct Call {
    direction: Direction,
    from: SymbolSummary,
    to: SymbolSummary,
    from_ranges: Vec<TextRange>,
}

// Bound fan-out for ambiguous selections. Large sets of call sites stay
// accessible as consecutive chunks through the same pagination interface.
const MAX_CALL_ROOTS: usize = 8;
const SITES_PER_ROW: usize = 64;

fn append_calls(
    out: &mut Vec<Call>,
    direction: Direction,
    from: &CallHierarchyItem,
    to: &CallHierarchyItem,
    mut ranges: Vec<Range>,
) {
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    ranges.dedup();
    let row = |sites: &[Range]| Call {
        direction,
        from: call_symbol(from),
        to: call_symbol(to),
        from_ranges: sites.iter().copied().map(normalize_range).collect(),
    };
    if ranges.is_empty() {
        out.push(row(&[]));
    } else {
        out.extend(ranges.chunks(SITES_PER_ROW).map(row));
    }
}

fn calls(
    s: &WorkspaceSession,
    path: &Path,
    position: Position,
    direction: Direction,
    page: Page,
) -> ResultOf<Value> {
    require(s, "callHierarchyProvider")?;
    let mut roots = s
        .request_typed::<request::CallHierarchyPrepare>(CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams::new(
                s.text_document_identifier(path)?,
                position,
            ),
            work_done_progress_params: Default::default(),
        })?
        .unwrap_or_default();
    roots.sort_by(|a, b| {
        (a.uri.as_str(), a.selection_range.start).cmp(&(b.uri.as_str(), b.selection_range.start))
    });
    let mut edges = Vec::new();
    for root in roots.iter().take(MAX_CALL_ROOTS) {
        // Echo the original server item, including opaque data.
        if direction != Direction::Outgoing {
            let incoming = s.request_typed::<request::CallHierarchyIncomingCalls>(
                CallHierarchyIncomingCallsParams {
                    item: root.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )?;
            for call in incoming.unwrap_or_default() {
                append_calls(
                    &mut edges,
                    Direction::Incoming,
                    &call.from,
                    root,
                    call.from_ranges,
                );
            }
        }
        if direction != Direction::Incoming {
            let outgoing = s.request_typed::<request::CallHierarchyOutgoingCalls>(
                CallHierarchyOutgoingCallsParams {
                    item: root.clone(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                },
            )?;
            for call in outgoing.unwrap_or_default() {
                append_calls(
                    &mut edges,
                    Direction::Outgoing,
                    root,
                    &call.to,
                    call.from_ranges,
                );
            }
        }
    }
    edges.sort_by(|a, b| {
        a.direction
            .cmp(&b.direction)
            .then_with(|| location_key(&a.from.location).cmp(&location_key(&b.from.location)))
            .then_with(|| location_key(&a.to.location).cmp(&location_key(&b.to.location)))
    });
    let (data, page) = page.items(edges)?;
    Ok(json!({
        "data": data, "page": page, "direction": direction,
        "prepared": roots.len(), "roots_truncated": roots.len() > MAX_CALL_ROOTS,
    }))
}
