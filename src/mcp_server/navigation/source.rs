//! Rust-analyzer attaches comments and attributes to the full declaration range.

use super::*;
use crate::mcp_server::snapshot::{Snapshot, fingerprint};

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
    revision: Option<&str>,
    page: Page,
) -> ResultOf<Paged<Source>> {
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
    let entry = if let Some(macro_name) = name.and_then(|name| name.strip_suffix('!')) {
        symbols::retain_macro(&mut symbols, &document.text, macro_name);
        select(&symbols, None, position)?
    } else {
        select(&symbols, name, position)?
    };
    let start = byte_offset(&document.text, to_lsp_position(entry.range.start))?;
    let end = byte_offset(&document.text, to_lsp_position(entry.range.end))?;
    let source = document
        .text
        .get(start..end)
        .filter(|source| !source.is_empty())
        .ok_or_else(|| protocol("invalid declaration range from analyzer"))?;
    let key = format!("{:016x}", fingerprint((document.fingerprint(), start, end)));
    if revision.is_some_and(|expected| expected != key) {
        return Err(invalid(
            "symbol or document changed, restart from offset zero without revision",
        ));
    }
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
    Ok(Paged::new(data, page))
}

fn select<'a>(
    symbols: &'a [OutlineSymbol],
    name: Option<&str>,
    position: Option<Position>,
) -> ResultOf<&'a OutlineSymbol> {
    let mut matches = symbols.iter().filter(|entry| {
        let symbol = &entry.symbol;
        let range = &symbol.location.range;
        name.is_none_or(|name| symbol.name == name)
            && position.is_none_or(|at| {
                to_lsp_position(range.start) <= at && at < to_lsp_position(range.end)
            })
    });
    let found = matches.next().ok_or_else(|| {
        invalid("no matching declaration, use document_symbols to find its name and position")
    })?;
    if matches.next().is_some() {
        return Err(invalid(
            "ambiguous symbol, pass position from document_symbols",
        ));
    }
    // Flat SymbolInformation can point to a different file or just the name.
    if found.depth.is_none() {
        return Err(unsupported(
            "read_symbol requires hierarchical document symbols",
        ));
    }
    Ok(found)
}
