//! Request-scoped helpers shared by the read-only tool routers.
use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

type Failure = WorkspaceSessionError;
const DEFAULT_ITEMS: usize = 100;
const ITEM_BUDGET: usize = 128 * 1024;
pub(super) const RESPONSE_BUDGET: usize = 512 * 1024;

pub(super) fn invalid(message: &str) -> Failure {
    Failure::InvalidInput(message.into())
}

pub(super) fn unsupported(message: &str) -> Failure {
    Failure::Unsupported(message.into())
}

pub(super) fn not_ready(message: &str) -> Failure {
    Failure::NotReady(message.into())
}

pub(super) fn protocol(message: &str) -> Failure {
    crate::lsp_client::SessionError::Protocol(message.into()).into()
}

pub(super) fn to_lsp_range(range: TextRange) -> Range {
    Range::new(to_lsp_position(range.start), to_lsp_position(range.end))
}

pub(super) fn byte_offset(text: &str, position: Position) -> Result<usize, Failure> {
    let mut start = 0;
    for _ in 0..position.line {
        start += text[start..]
            .find('\n')
            .ok_or_else(|| invalid("line outside document"))?
            + 1;
    }
    let line = text[start..].split('\n').next().unwrap_or_default();
    let line = line.strip_suffix('\r').unwrap_or(line);
    let column = position.character as usize;
    if !line.is_char_boundary(column) {
        return Err(invalid("column outside line or inside UTF-8 character"));
    }
    Ok(start + column)
}

fn capabilities(session: &WorkspaceSession) -> Result<&lsp_types::ServerCapabilities, Failure> {
    session
        .ready_state()
        .map(|ready| &ready.server_capabilities)
        .ok_or_else(|| not_ready("server capabilities unavailable"))
}

pub(super) fn require_utf8(session: &WorkspaceSession) -> Result<(), Failure> {
    if capabilities(session)?.position_encoding != Some(lsp_types::PositionEncodingKind::UTF8) {
        return Err(unsupported("analyzer did not negotiate UTF-8 positions"));
    }
    Ok(())
}

pub(super) fn require(session: &WorkspaceSession, name: &str) -> Result<(), Failure> {
    let caps = serde_json::to_value(capabilities(session)?)
        .map_err(|_| protocol("invalid server capabilities"))?;
    let value = name.split('.').fold(&caps, |value, key| &value[key]);
    if value == true || value.is_object() {
        Ok(())
    } else {
        Err(unsupported(name))
    }
}

// Most rust-analyzer extensions have no corresponding initialize flag.
// Respect explicit opt-outs and handle MethodNotFound on the actual request.
pub(super) fn extension(session: &WorkspaceSession, name: &str) -> Result<(), Failure> {
    if capabilities(session)?
        .experimental
        .as_ref()
        .is_some_and(|v| v[name] == false)
    {
        return Err(unsupported(name));
    }
    Ok(())
}

/// Schema for legacy read results with optional pagination. Dynamic tool
/// results use the same serialized metadata as the typed output schema.
#[derive(Serialize, JsonSchema)]
pub(super) struct Paged<T> {
    #[serde(flatten)]
    result: ReadOnlyToolResult<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<PageMetadata>,
}

#[derive(Serialize, JsonSchema)]
struct PageMetadata {
    offset: usize,
    returned: usize,
    total: usize,
    truncated: bool,
    next_offset: Option<usize>,
    unit: &'static str,
}

#[derive(Clone, Copy, Default, Deserialize, JsonSchema)]
pub(super) struct Page {
    /// Zero-based item index or UTF-8 byte offset.
    #[serde(default)]
    pub(super) offset: usize,
    /// Items or bytes. Follow page.next_offset to continue.
    pub(super) limit: Option<usize>,
}

impl Page {
    pub(super) fn locations<T: Serialize>(
        self,
        mut values: Vec<DocumentLocation>,
        wrap: impl Fn(DocumentLocation) -> T,
    ) -> Result<Value, Failure> {
        // Preserve analyzer ranking for legacy calls. Map iteration order is
        // not stable across requests, so sort before slicing multi-page data.
        if self.offset == 0 && self.limit.is_none() && values.len() <= DEFAULT_ITEMS {
            let (items, _) = self.items(values.iter().collect())?;
            if items.len() == values.len() {
                return Ok(json!({"data":items}));
            }
        }
        values
            .sort_unstable_by(|a, b| navigation::location_key(a).cmp(&navigation::location_key(b)));
        let (data, page) = self.items(values)?;
        let data: Vec<_> = data.into_iter().map(wrap).collect();
        Ok(json!({"data":data, "page":page}))
    }

    fn bounds(self, total: usize, default: usize, max: usize) -> Result<(usize, usize), Failure> {
        let limit = self.limit.unwrap_or(default);
        if self.offset > total || limit == 0 {
            return Err(invalid("offset exceeds result size or limit is zero"));
        }
        Ok((
            self.offset,
            total.min(self.offset.saturating_add(limit.min(max))),
        ))
    }

    fn metadata(self, unit: &'static str, end: usize, total: usize) -> Value {
        json!(PageMetadata {
            offset: self.offset,
            returned: end - self.offset,
            total,
            truncated: end < total,
            next_offset: (end < total).then_some(end),
            unit,
        })
    }

    pub(super) fn items<T: Serialize>(self, values: Vec<T>) -> Result<(Vec<T>, Value), Failure> {
        let total = values.len();
        let (start, end) = self.bounds(total, DEFAULT_ITEMS, 500)?;
        let mut page = Vec::with_capacity(end - start);
        let mut remaining = ITEM_BUDGET;
        for item in values.into_iter().skip(start).take(end - start) {
            let bytes = serde_json::to_vec(&item)
                .map_err(|_| protocol("invalid result item"))?
                .len();
            if bytes > remaining {
                if page.is_empty() {
                    return Err(invalid(
                        "individual result exceeds 128 KiB, narrow the request",
                    ));
                }
                break;
            }
            remaining -= bytes;
            page.push(item);
        }
        let meta = self.metadata("items", start + page.len(), total);
        Ok((page, meta))
    }

    pub(super) fn text(self, text: &str) -> Result<(&str, Value), Failure> {
        self.text_page(text, 16 * 1024, 64 * 1024, false)
    }

    pub(super) fn source(self, text: &str) -> Result<(&str, Value), Failure> {
        self.text_page(text, 4096, 8192, true)
    }

    fn text_page(
        self,
        text: &str,
        default: usize,
        max: usize,
        prefer_lines: bool,
    ) -> Result<(&str, Value), Failure> {
        let (start, end) = self.bounds(text.len(), default, max)?;
        if !text.is_char_boundary(start) {
            return Err(invalid("offset inside UTF-8 character"));
        }
        let mut end = text.floor_char_boundary(end);
        // A long single line must still make progress at a UTF-8 boundary.
        if prefer_lines
            && end < text.len()
            && let Some(newline) = text[start..end].rfind('\n')
        {
            end = start + newline + 1;
        }
        if start == end && start < text.len() {
            return Err(invalid("limit is smaller than the next UTF-8 character"));
        }
        Ok((&text[start..end], self.metadata("bytes", end, text.len())))
    }
}

impl RustAnalyzerMcpServer {
    pub(super) async fn query(
        &self,
        root: PathBuf,
        operation: &'static str,
        f: impl FnOnce(&WorkspaceSession) -> Result<Value, Failure> + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        self.read_workspace(root, operation, move |session| {
            let mut result = f(session)?;
            result["execution"] = json!(ToolExecutionSummary::default());
            let text = result.to_string();
            if text.len() > RESPONSE_BUDGET {
                return Err(invalid(
                    "response exceeds 512 KiB, reduce the page or batch size",
                ));
            }
            Ok(CallToolResult {
                content: vec![rmcp::model::Content::text(text)],
                structured_content: Some(result),
                is_error: Some(false),
                meta: None,
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_pages_make_progress_without_splitting_code_points() {
        let page = |offset, limit| Page {
            offset,
            limit: Some(limit),
        };
        let s = "xя🦀";
        let (first, meta) = page(0, 2).text(s).unwrap();
        assert_eq!(first, "x");
        assert_eq!(meta["next_offset"], 1);
        assert_eq!(page(1, 6).text(s).unwrap().0, "я🦀");
        assert!(page(2, 4).text(s).is_err());
        assert!(page(3, 3).text(s).is_err());
        assert!(page(0, 0).text(s).is_err());
        assert!(page(usize::MAX, 2).text(s).is_err());
        assert!(page(s.len(), 1).text(s).unwrap().1["next_offset"].is_null());
    }

    #[test]
    fn source_pages_keep_complete_lines_and_advance_on_long_utf8_lines() {
        let text = "a\r\n🦀🦀\nlast";
        let mut page = Page {
            offset: 0,
            limit: Some(7),
        };
        let (first, meta) = page.source(text).unwrap();
        assert_eq!(first, "a\r\n");
        assert_eq!(meta["next_offset"], 3);
        page.offset = 3;
        assert_eq!(page.source(text).unwrap().0, "🦀");
        page.offset = 4;
        assert!(page.source(text).is_err());
        let long = "x".repeat(9000);
        assert_eq!(Page::default().source(&long).unwrap().0.len(), 4096);
        assert_eq!(
            Page {
                offset: 0,
                limit: Some(usize::MAX)
            }
            .source(&long)
            .unwrap()
            .0
            .len(),
            8192
        );
    }

    #[test]
    fn offsets_handle_empty_lines_and_crlf() {
        let s = "a\r\n🦀\n";
        assert_eq!(byte_offset(s, Position::new(1, 4)).unwrap(), 7);
        assert_eq!(byte_offset(s, Position::new(2, 0)).unwrap(), 8);
        for (line, col) in [(0, 2), (1, 2), (3, 0)] {
            assert!(byte_offset(s, Position::new(line, col)).is_err());
        }
    }

    #[test]
    fn oversized_collections_stop_between_items() {
        let page = Page::default();
        let (items, meta) = page.items(vec!["s".repeat(70_000); 3]).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(meta["next_offset"], 1);
        assert!(page.items(vec!["s".repeat(ITEM_BUDGET)]).is_err());
        assert_eq!(page.items(vec![0; 505]).unwrap().0.len(), 100);
    }
}
