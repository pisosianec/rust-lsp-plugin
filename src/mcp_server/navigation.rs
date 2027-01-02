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

type ResultOf<T> = Result<T, WorkspaceSessionError>;

#[derive(Deserialize, JsonSchema)]
struct OutlineInput {
    #[serde(flatten)]
    file: input::File,
    #[serde(flatten)]
    filter: symbols::OutlineFilter,
}

#[derive(Deserialize, JsonSchema)]
struct ImplementationsInput {
    #[serde(flatten)]
    target: input::Point,
    #[serde(default)]
    mode: implementations::Mode,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("allOf" = [
    {"anyOf":[{"required":["symbol"]}, {"required":["position"]}, input::located()]},
    {"not":{"allOf":[{"required":["position"]}, input::located()]}}
]))]
struct SourceInput {
    #[serde(flatten)]
    target: input::OptionalPoint,
    /// Exact name. Use name! for a macro or add position to disambiguate.
    symbol: Option<String>,
    #[serde(default)]
    mode: source::Mode,
    /// Copy data.revision when continuing a page.
    revision: Option<String>,
    #[serde(flatten)]
    page: Page,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DirectionInput {
    In,
    Out,
    Both,
    Incoming,
    Outgoing,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(from = "DirectionInput", rename_all = "snake_case")]
enum Direction {
    Incoming,
    Outgoing,
    #[default]
    Both,
}

impl From<DirectionInput> for Direction {
    fn from(input: DirectionInput) -> Self {
        match input {
            DirectionInput::In | DirectionInput::Incoming => Self::Incoming,
            DirectionInput::Out | DirectionInput::Outgoing => Self::Outgoing,
            DirectionInput::Both => Self::Both,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct CallsInput {
    #[serde(flatten)]
    target: input::Point,
    #[serde(default)]
    direction: Direction,
    #[serde(flatten)]
    page: Page,
}

#[tool_router(router = navigation_router, vis = "pub(super)")]
impl RustAnalyzerMcpServer {
    #[tool(
        description = "Find implementations. Fast uses LSP. Extended also checks local trait and type impls in referenced files. See limitations.",
        output_schema = output_schema::<implementations::Matches<DocumentLocation>>()
    )]
    async fn implementations(
        &self,
        params: Parameters<input::Request<ImplementationsInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, ImplementationsInput { target, mode, page }) = params.0.split()?;
        let (path, position) = target.resolve(&root)?;
        self.query(root, ToolId::Implementations, move |s| {
            implementations::find(s, &path, to_lsp_position(position), mode, page)
        })
        .await
    }

    #[tool(
        description = "Filter before paging by name substring, kind (one or many), depth or max_depth (root 0). Pass at as position to read_symbol. detail=full includes both ranges.",
        output_schema = output_schema::<symbols::Listing<Vec<OutlineSymbol>>>()
    )]
    async fn document_symbols(
        &self,
        params: Parameters<input::Request<input::PagedInput<OutlineInput>>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (root, input::PagedInput { target, page }) = params.0.split()?;
        let path = target.file.resolve(&root)?;
        self.query(root, ToolId::DocumentSymbols, move |s| {
            symbols::outline(s, document_symbols(s, &path)?, target.filter, page)
        })
        .await
    }

    #[tool(
        description = "Read one declaration with comments and attributes. mode=signature omits the body. Prefer loc or at as position. Ambiguous names return candidate locs. Keep mode and revision for page.next_offset (4096 bytes, max 8192).",
        output_schema = output_schema::<Paged<source::Source>>()
    )]
    async fn read_symbol(
        &self,
        params: Parameters<input::Request<SourceInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (
            root,
            SourceInput {
                target,
                symbol,
                mode,
                revision,
                page,
            },
        ) = params.0.split()?;
        let (path, position) = target.optional(&root)?;
        paths::record_named(symbol.is_some());
        let result = self
            .read_workspace(root, ToolId::ReadSymbol, move |s| {
                source::read(
                    s,
                    &path,
                    symbol.as_deref(),
                    position.map(to_lsp_position),
                    mode,
                    revision.as_deref(),
                    page,
                )
            })
            .await?;
        match result {
            source::Read::Found(page) => completed(page),
            source::Read::Ambiguous(options) => Err(options.into_error()),
        }
    }

    #[tool(
        description = "Trace direct callers (in) and callees (out) by root. sites belong to the caller. Use references for non-call uses.",
        output_schema = output_schema::<Calls>()
    )]
    async fn call_hierarchy(
        &self,
        params: Parameters<input::Request<CallsInput>>,
    ) -> Result<CallToolResult, ErrorData> {
        let (
            root,
            CallsInput {
                target,
                direction,
                page,
            },
        ) = params.0.split()?;
        let (path, position) = target.resolve(&root)?;
        self.query(root, ToolId::CallHierarchy, move |s| {
            calls(s, &path, to_lsp_position(position), direction, page)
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

#[derive(Serialize, JsonSchema)]
pub(super) struct OutlineSymbol {
    #[serde(flatten)]
    pub(super) symbol: SymbolSummary,
    pub(super) range: TextRange,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) depth: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct OutlineEntry {
    name: String,
    kind: String,
    #[serde(flatten)]
    target: OutlineTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum OutlineTarget {
    Local { at: TextPosition },
    External { loc: String },
}

impl Compact for Vec<OutlineSymbol> {
    type Output = Vec<OutlineEntry>;

    fn compact(self, view: &View) -> Self::Output {
        let mut parents = BTreeMap::new();
        self.into_iter()
            .map(|entry| {
                let symbol = entry.symbol;
                let mut parent = symbol.container_name;
                if let Some(depth) = entry.depth {
                    // A page may start inside a declaration whose parent is off-page.
                    parents.retain(|level, _| *level < depth);
                    if depth > 0 && parents.get(&(depth - 1)) == parent.as_ref() {
                        parent = None;
                    }
                    parents.insert(depth, symbol.name.clone());
                }
                let target = if view.is_document(&symbol.location.document_path) {
                    OutlineTarget::Local {
                        at: symbol.location.range.start,
                    }
                } else {
                    OutlineTarget::External {
                        loc: view.loc(&symbol.location),
                    }
                };
                OutlineEntry {
                    name: symbol.name,
                    kind: symbols::compact_kind(symbol.kind),
                    target,
                    parent,
                    depth: entry.depth.filter(|depth| *depth > 0),
                }
            })
            .collect()
    }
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
            .map(normalize_flat_symbol)
            .map(|symbol| OutlineSymbol {
                range: symbol.location.range.clone(),
                symbol,
                detail: None,
                depth: None,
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
            symbol: SymbolSummary {
                name: symbol.name.clone(),
                kind: symbol_kind_name(symbol.kind),
                location: DocumentLocation {
                    document_path: path.to_owned(),
                    range: normalize_range(symbol.selection_range),
                },
                container_name: container.map(str::to_owned),
            },
            range: normalize_range(symbol.range),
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

#[derive(Clone, Copy, Serialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum EdgeDirection {
    Incoming,
    Outgoing,
}

#[derive(Serialize, JsonSchema)]
struct Call {
    direction: EdgeDirection,
    from: SymbolSummary,
    to: SymbolSummary,
    from_ranges: Vec<TextRange>,
}

#[derive(Serialize, JsonSchema)]
struct Calls {
    #[serde(flatten)]
    edges: Paged<Vec<Call>>,
    direction: Direction,
    prepared: usize,
    roots_truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct GroupedCalls {
    #[serde(flatten)]
    groups: Paged<Vec<CallGroup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prepared: Option<usize>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    roots_truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct CallGroup {
    root: CompactSymbol,
    #[serde(rename = "in", skip_serializing_if = "Vec::is_empty")]
    incoming: Vec<CallPeer>,
    #[serde(rename = "out", skip_serializing_if = "Vec::is_empty")]
    outgoing: Vec<CallPeer>,
}

#[derive(Serialize, JsonSchema)]
struct CallPeer {
    #[serde(flatten)]
    symbol: CompactSymbol,
    sites: Vec<TextRange>,
}

impl Compact for Calls {
    type Output = GroupedCalls;

    fn compact(self, view: &View) -> GroupedCalls {
        GroupedCalls {
            groups: self.edges.map_compact(|edges| group_calls(edges, view)),
            prepared: (self.roots_truncated || self.prepared != 1).then_some(self.prepared),
            roots_truncated: self.roots_truncated,
        }
    }
}

fn group_calls(edges: Vec<Call>, view: &View) -> Vec<CallGroup> {
    let mut groups: Vec<CallGroup> = Vec::new();
    for edge in edges {
        let (root, peer) = match edge.direction {
            EdgeDirection::Incoming => (edge.to, edge.from),
            EdgeDirection::Outgoing => (edge.from, edge.to),
        };
        let root = root.compact(view);
        let index = groups
            .iter()
            .position(|group| group.root == root)
            .unwrap_or_else(|| {
                groups.push(CallGroup {
                    root,
                    incoming: Vec::new(),
                    outgoing: Vec::new(),
                });
                groups.len() - 1
            });
        let group = &mut groups[index];
        let peers = match edge.direction {
            EdgeDirection::Incoming => &mut group.incoming,
            EdgeDirection::Outgoing => &mut group.outgoing,
        };
        // Each row holds one chunk of sites in the caller, including outgoing edges.
        peers.push(CallPeer {
            symbol: peer.compact(view),
            sites: edge.from_ranges,
        });
    }
    groups
}

// Bound fan-out for ambiguous selections. Large sets of call sites stay
// accessible as consecutive chunks through the same pagination interface.
const MAX_CALL_ROOTS: usize = 8;
const SITES_PER_ROW: usize = 64;

fn append_calls(
    out: &mut Vec<Call>,
    direction: EdgeDirection,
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
) -> ResultOf<Calls> {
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
                    EdgeDirection::Incoming,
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
                    EdgeDirection::Outgoing,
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
    Ok(Calls {
        edges: Paged::new(data, page),
        direction,
        prepared: roots.len(),
        roots_truncated: roots.len() > MAX_CALL_ROOTS,
    })
}
