//! Rust-analyzer attaches comments and attributes to the full declaration range.

use super::*;
use crate::mcp_server::snapshot::{Snapshot, fingerprint};
use proc_macro2::{Delimiter, TokenTree};

#[derive(Clone, Copy, Default, Deserialize, JsonSchema, Hash)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Body,
    Signature,
}

pub(super) enum Read {
    Found(Paged<Source>),
    Ambiguous(Ambiguity),
}

pub(super) struct Ambiguity {
    candidates: Vec<SymbolSummary>,
    total: usize,
}

impl Ambiguity {
    pub(super) fn into_error(self) -> ErrorData {
        // Path shortening uses the request's view, outside the blocking read.
        let candidates = paths::with_view(|view| self.candidates.compact(view));
        ServerError::invalid_input("ambiguous symbol, retry with a candidate loc")
            .with_operation(ToolId::ReadSymbol.name())
            .with_details(serde_json::json!({
                "total": self.total,
                "truncated": candidates.len() < self.total,
                "candidates": candidates,
            }))
            .into()
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Source {
    #[serde(serialize_with = "paths::serialize")]
    document_path: PathBuf,
    symbol: String,
    #[serde(flatten)]
    snapshot: SnapshotInfo,
    #[serde(flatten)]
    declaration: Declaration,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompactSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(flatten)]
    snapshot: Option<SnapshotInfo>,
    #[serde(flatten)]
    declaration: Declaration,
}

#[derive(Serialize, JsonSchema)]
struct Declaration {
    range: TextRange,
    revision: String,
    text: String,
}

impl Compact for Source {
    type Output = CompactSource;

    fn compact(self, view: &View) -> CompactSource {
        CompactSource {
            symbol: (!view.named()).then_some(self.symbol),
            snapshot: self.snapshot.compact(),
            declaration: self.declaration,
        }
    }
}

pub(super) fn read(
    session: &WorkspaceSession,
    path: &Path,
    name: Option<&str>,
    position: Option<Position>,
    mode: Mode,
    revision: Option<&str>,
    page: Page,
) -> ResultOf<Read> {
    if name.is_none() && position.is_none() || name.is_some_and(|n| n.trim().is_empty()) {
        return Err(invalid(
            "provide a symbol name or a position on its declaration",
        ));
    }
    if page.offset != 0 && revision.is_none() {
        return Err(invalid("continue with data.revision and page.next_offset"));
    }
    let document = Snapshot::capture(session, path, None)?;
    if let Some(point) = position {
        byte_offset(&document.text, point)?;
    }
    require(session, "documentSymbolProvider")?;
    let mut symbols = outline(
        &document.path,
        session.document_symbols_for(document.id.clone())?,
    );
    document.check_unchanged()?;
    let macro_name = name.and_then(|name| name.strip_suffix('!'));
    symbols.retain(|entry| {
        let range = &entry.symbol.location.range;
        let named = match macro_name {
            Some(id) => entry.symbol.name.trim_start_matches("r#") == id.trim_start_matches("r#"),
            None => name.is_none_or(|name| entry.symbol.name == name),
        };
        named
            && position.is_none_or(|at| {
                to_lsp_position(range.start) <= at && at < to_lsp_position(range.end)
            })
    });
    if macro_name.is_some() || symbols.len() > 1 {
        symbols::classify_candidates(&mut symbols, &document.text);
    }
    if macro_name.is_some() {
        symbols.retain(|entry| entry.symbol.kind == "macro");
    }
    let entry = symbols.first().ok_or_else(|| {
        invalid("no matching declaration, use document_symbols to find its name and position")
    })?;
    // Flat SymbolInformation can point to a different file or just the name.
    if entry.depth.is_none() {
        return Err(unsupported(
            "read_symbol requires hierarchical document symbols",
        ));
    }
    if symbols.len() > 1 {
        return Ok(Read::Ambiguous(Ambiguity {
            total: symbols.len(),
            candidates: symbols.into_iter().take(8).map(|row| row.symbol).collect(),
        }));
    }
    let start = byte_offset(&document.text, to_lsp_position(entry.range.start))?;
    let end = byte_offset(&document.text, to_lsp_position(entry.range.end))?;
    let source = document
        .text
        .get(start..end)
        .filter(|source| !source.is_empty())
        .ok_or_else(|| protocol("invalid declaration range from analyzer"))?;
    let key = format!(
        "{:016x}",
        fingerprint((document.fingerprint(), start, end, mode))
    );
    if revision.is_some_and(|expected| expected != key) {
        return Err(invalid(
            "symbol, mode or document changed, restart from offset zero without revision",
        ));
    }
    let source = match mode {
        Mode::Body => source,
        Mode::Signature => signature(source, &entry.symbol.kind)?,
    };
    let (text, page) = page.source(source)?;
    let data = Source {
        snapshot: SnapshotInfo::from(&document),
        document_path: document.path,
        symbol: entry.symbol.name.clone(),
        declaration: Declaration {
            range: entry.range.clone(),
            revision: key,
            text: text.to_owned(),
        },
    };
    Ok(Read::Found(Paged::new(data, page)))
}

// Use the last outer group, not the first brace. A signature can contain
// const generics, attributes, strings and even macro invocations with braces.
fn signature<'a>(source: &'a str, kind: &str) -> ResultOf<&'a str> {
    let tokens = symbols::tokens(source)
        .map_err(|_| invalid("cannot isolate the signature, retry with mode=body"))?;
    let mut last = None;
    let mut macro_argument = false;
    let mut angles = 0usize;
    let mut macro_rules = false;
    for token in tokens {
        macro_argument = matches!(&last, Some(TokenTree::Punct(p)) if p.as_char() == '!');
        if let TokenTree::Punct(punct) = &token {
            match punct.as_char() {
                ';' if macro_rules => break,
                '!' if matches!(&last, Some(TokenTree::Ident(word)) if word == "macro_rules") => {
                    macro_rules = true;
                }
                '<' => angles += 1,
                '>' if matches!(&last, Some(TokenTree::Punct(p)) if p.as_char() == '-') => {}
                '>' => angles = angles.saturating_sub(1),
                '=' if angles == 0 && matches!(kind, "constant" | "variable" | "enum_member") => {
                    return Ok(source[..punct.span().byte_range().start].trim_end());
                }
                _ => {}
            }
        }
        last = Some(token);
    }
    if let Some(TokenTree::Group(body)) = last
        && (macro_rules
            || (body.delimiter() == Delimiter::Brace
                && (!macro_argument || kind == "function" || kind == "method")))
    {
        return Ok(source[..body.span().byte_range().start].trim_end());
    }
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_keep_original_bytes_and_exclude_only_the_outer_body() {
        let head = "/// Café {\r\n#[doc = \"}\"]\r\npub async fn f<T>(a: [u8; 4]) -> A<{ N + 1 }>\r\nwhere T: Fn() -> i32,";
        let text = format!("{head}\r\n{{ let s = r#\"}}\"#; }}");
        assert_eq!(signature(&text, "function").unwrap(), head);
        for (kind, input, expected) in [
            ("method", "fn required(&self);", "fn required(&self);"),
            ("struct", "struct Pair(u32, u32);", "struct Pair(u32, u32);"),
            ("struct", "struct S { field: u8 }", "struct S"),
            ("interface", "trait A { fn run(); }", "trait A"),
            (
                "constant",
                "const V: A<B = C> = init();",
                "const V: A<B = C>",
            ),
            (
                "constant",
                "const C: &'static dyn T<fn() -> i32, Item = u8> = &X;",
                "const C: &'static dyn T<fn() -> i32, Item = u8>",
            ),
            ("field", "field: ty!{u32}", "field: ty!{u32}"),
            ("enum_member", "A = { 1 }", "A"),
            ("function", "fn exit() -> ! { loop {} }", "fn exit() -> !"),
            ("method", "fn macro_rules();", "fn macro_rules();"),
            ("function", "macro_rules! m ( () => {} );", "macro_rules! m"),
            ("function", "fn f() -> ty!{};", "fn f() -> ty!{};"),
        ] {
            assert_eq!(signature(input, kind).unwrap(), expected);
        }
        assert!(signature("fn broken() {", "function").is_err());
    }
}
