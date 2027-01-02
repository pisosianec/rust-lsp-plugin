//! Recover Rust macro declarations from LSP function hits, before filtering and paging.

use super::navigation::OutlineSymbol;
use super::query::*;
use super::snapshot::Snapshot;
use super::*;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

// The analyzer applies its own cap before MCP can filter by declaration kind.
// Keep the response bounded even for an empty name in a large workspace.
pub(super) const SEARCH_LIMIT: usize = 32_768;
const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_FILES: usize = 4096;
const MAX_DOC_CHARS: usize = 160;

type ResultOf<T> = Result<T, WorkspaceSessionError>;

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Filter {
    Macro,
}

// Keep the accepted outline filters and the analyzer's wire names in sync.
macro_rules! symbol_kinds {
    ($($variant:ident => $lsp:ident, $name:literal $(, $alias:ident => $short:literal)?;)+) => {
        #[derive(Deserialize, JsonSchema)]
        enum Kind {
            $(
                #[serde(rename = $name)] $variant,
                $(#[serde(rename = $short)] $alias,)?
            )+
            #[serde(rename = "macro")]
            Macro,
        }

        impl Kind {
            fn name(&self) -> &'static str {
                match self {
                    $(Self::$variant $(| Self::$alias)? => $name,)+
                    Self::Macro => "macro",
                }
            }
        }

        pub(super) fn compact_kind(kind: String) -> String {
            match kind.as_str() {
                $($($name => $short.into(),)?)+
                _ => kind,
            }
        }

        pub(super) fn symbol_kind_name(kind: SymbolKind) -> String {
            match kind {
                $(SymbolKind::$lsp => $name.to_owned(),)+
                _ => serde_json::to_value(kind)
                    .ok()
                    .and_then(|value| value.as_i64().map(|raw| format!("unknown_{raw}")))
                    .unwrap_or_else(|| "unknown".to_owned()),
            }
        }
    };
}

symbol_kinds! {
    File => FILE, "file";
    Module => MODULE, "module", Mod => "mod";
    Namespace => NAMESPACE, "namespace";
    Package => PACKAGE, "package";
    Class => CLASS, "class";
    Method => METHOD, "method";
    Property => PROPERTY, "property";
    Field => FIELD, "field";
    Constructor => CONSTRUCTOR, "constructor";
    Enum => ENUM, "enum";
    Interface => INTERFACE, "interface";
    Function => FUNCTION, "function", Fn => "fn";
    Variable => VARIABLE, "variable", Var => "var";
    Constant => CONSTANT, "constant", Const => "const";
    String => STRING, "string";
    Number => NUMBER, "number";
    Boolean => BOOLEAN, "boolean";
    Array => ARRAY, "array";
    Object => OBJECT, "object";
    Key => KEY, "key";
    Null => NULL, "null";
    EnumMember => ENUM_MEMBER, "enum_member";
    Struct => STRUCT, "struct";
    Event => EVENT, "event";
    Operator => OPERATOR, "operator";
    TypeParameter => TYPE_PARAMETER, "type_parameter";
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum Kinds {
    One(Kind),
    Any(Vec<Kind>),
}

#[derive(Default, Deserialize, JsonSchema)]
pub(super) struct OutlineFilter {
    /// Case-sensitive literal substring.
    name: Option<String>,
    /// Accepts both compact and full kinds, e.g. ["fn","method"].
    kind: Option<Kinds>,
    /// Exact nesting level.
    depth: Option<usize>,
    /// Inclusive nesting limit.
    max_depth: Option<usize>,
}

impl OutlineFilter {
    fn kinds(&self) -> ResultOf<&[Kind]> {
        match &self.kind {
            None => Ok(&[]),
            Some(Kinds::One(kind)) => Ok(std::slice::from_ref(kind)),
            Some(Kinds::Any(kinds)) if !kinds.is_empty() => Ok(kinds),
            _ => Err(invalid("kind must contain at least one symbol kind")),
        }
    }

    fn retain(&self, symbols: &mut Vec<OutlineSymbol>) -> ResultOf<bool> {
        if let (Some(level), Some(max)) = (self.depth, self.max_depth)
            && level > max
        {
            return Err(invalid("depth exceeds max_depth"));
        }
        let mut incomplete = false;
        symbols.retain(|entry| {
            if self
                .name
                .as_ref()
                .is_some_and(|part| !entry.symbol.name.contains(part))
            {
                return false;
            }
            match entry.depth {
                Some(level) => {
                    self.depth.is_none_or(|depth| level == depth)
                        && self.max_depth.is_none_or(|max| level <= max)
                }
                None if self.depth.is_some() || self.max_depth.is_some() => {
                    incomplete = true;
                    false
                }
                None => true,
            }
        });
        Ok(incomplete)
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Listing<T> {
    #[serde(flatten)]
    result: Paged<T>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    incomplete: bool,
}

impl<T: Compact> Compact for Listing<T> {
    type Output = Listing<T::Output>;

    fn schema() -> Arc<serde_json::Map<String, serde_json::Value>> {
        plain_schema::<CompactExecuted<Listing<Views<T, T::Output>>>>()
    }

    fn compact(self, view: &View) -> Self::Output {
        Listing {
            result: self.result.compact(view),
            incomplete: self.incomplete,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Hit<T> {
    #[serde(flatten)]
    symbol: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc: Option<String>,
}

impl Compact for Vec<Hit<SymbolSummary>> {
    type Output = Vec<Hit<CompactSymbol>>;

    fn compact(self, view: &View) -> Self::Output {
        self.into_iter()
            .map(|hit| Hit {
                symbol: hit.symbol.compact(view),
                doc: hit.doc,
            })
            .collect()
    }
}

pub(super) fn search(
    session: &WorkspaceSession,
    query: &str,
    kind: Option<Filter>,
    page: Page,
) -> ResultOf<Listing<Vec<Hit<SymbolSummary>>>> {
    let name = query
        .strip_suffix('!')
        .unwrap_or(query)
        .trim_start_matches("r#");
    let macros_only = kind.is_some() || query.ends_with('!');
    let mut symbols = normalize_workspace_symbols(session.workspace_symbols(name)?);
    let capped = symbols.len() >= SEARCH_LIMIT;
    rank(&mut symbols, name);
    let mut hits = symbols
        .into_iter()
        .map(|symbol| Hit { symbol, doc: None })
        .collect::<Vec<_>>();
    let candidates = window(&mut hits, macros_only, page)?;
    let index = MacroIndex::collect(session, candidates.iter().map(|hit| &hit.symbol), None)?;
    for hit in candidates {
        hit.doc = index.classify(&mut hit.symbol);
    }
    if macros_only {
        hits.retain(|hit| hit.symbol.kind == "macro");
    }
    let (data, page) = page.items(hits)?;
    Ok(Listing {
        result: Paged::new(data, page),
        incomplete: capped || index.incomplete,
    })
}

pub(super) fn outline(
    session: &WorkspaceSession,
    mut symbols: Vec<OutlineSymbol>,
    filter: OutlineFilter,
    page: Page,
) -> ResultOf<Listing<Vec<OutlineSymbol>>> {
    let kinds = filter.kinds()?;
    let mut incomplete = filter.retain(&mut symbols)?;
    // Rust-analyzer reports macros as functions. Classify them before
    // applying a kind filter so they cannot occupy a function's page slot.
    let candidates = window(&mut symbols, !kinds.is_empty(), page)?;
    let classify = kinds.is_empty()
        || kinds
            .iter()
            .any(|kind| matches!(kind.name(), "function" | "macro"));
    if classify {
        let index = MacroIndex::collect(
            session,
            candidates.iter().map(|entry| &entry.symbol),
            Some(candidates),
        )?;
        for entry in candidates {
            index.classify(&mut entry.symbol);
        }
        incomplete |= index.incomplete;
    }
    if !kinds.is_empty() {
        symbols.retain(|entry| kinds.iter().any(|kind| kind.name() == entry.symbol.kind));
    }
    let (data, page) = page.items(symbols)?;
    Ok(Listing {
        result: Paged::new(data, page),
        incomplete,
    })
}

fn window<T>(rows: &mut [T], filtered: bool, page: Page) -> ResultOf<&mut [T]> {
    // Unfiltered queries never need to inspect source files beyond the requested page.
    if filtered {
        return Ok(rows);
    }
    let range = page.item_window(rows.len())?;
    Ok(&mut rows[range])
}

fn rank(symbols: &mut Vec<SymbolSummary>, query: &str) {
    // Keep literal hits ahead of fuzzy ones. Break ties by location so a
    // subsequent page cannot repeat or skip a hit when the index reorders.
    let needle = query.to_lowercase();
    symbols.sort_by_cached_key(|hit| {
        let key = hit.name.to_lowercase();
        let (path, start, end) = navigation::location_key(&hit.location);
        (
            key != needle,
            !key.contains(&needle),
            key,
            path.to_owned(),
            start,
            end,
        )
    });
    // An exported macro can be indexed in its defining module and at the
    // crate root. Count identical hits once, before taking a page.
    symbols.dedup();
}

#[derive(Default)]
struct MacroIndex {
    files: BTreeMap<PathBuf, BTreeMap<Position, Declaration>>,
    incomplete: bool,
}

struct Declaration {
    name: String,
    derive: bool,
    doc: Option<String>,
}

impl MacroIndex {
    fn collect<'a>(
        session: &WorkspaceSession,
        symbols: impl Iterator<Item = &'a SymbolSummary>,
        outline: Option<&[OutlineSymbol]>,
    ) -> ResultOf<Self> {
        let mut index = Self::default();
        let mut files = BTreeMap::<_, BTreeSet<_>>::new();
        for symbol in symbols.filter(|s| s.kind == "function") {
            let loc = &symbol.location;
            files
                .entry(&loc.document_path)
                .or_default()
                .insert(loc.range.start);
        }
        index.incomplete = files.len() > MAX_FILES;
        let mut source_bytes = 0;
        for (path, positions) in files.into_iter().take(MAX_FILES) {
            if !path.is_absolute() {
                index.incomplete = true;
                continue;
            }
            let source = match Snapshot::local(session, path, None) {
                Ok(snapshot) => snapshot,
                Err(
                    WorkspaceSessionError::InvalidInput(_)
                    | WorkspaceSessionError::Unsupported(_)
                    | WorkspaceSessionError::NotReady(_),
                ) => {
                    index.incomplete = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            source_bytes += source.text.len();
            if source_bytes > MAX_SOURCE_BYTES {
                index.incomplete = true;
                break;
            }
            // Only ask for declaration spans in candidate files. A syntax tree
            // would transfer the bodies of every function and macro as well.
            if !source.text.contains("macro") {
                continue;
            }
            source.verify(session)?;
            let entries;
            let rows = if let Some(rows) = outline {
                rows
            } else {
                entries = navigation::document_symbols(session, path)?;
                &entries
            };
            let mut declarations = BTreeMap::new();
            let starts = line_starts(&source.text);
            for entry in rows {
                let loc = &entry.symbol.location;
                if entry.symbol.kind != "function"
                    || &loc.document_path != path
                    || !positions.contains(&loc.range.start)
                {
                    continue;
                }
                if entry.range == loc.range {
                    // Flat document symbols lack a declaration header.
                    index.incomplete = true;
                    continue;
                }
                let Some(header) = header(&source.text, &starts, entry) else {
                    index.incomplete = true;
                    continue;
                };
                if let Some(decl) = declaration(header, &entry.symbol.name) {
                    declarations.insert(to_lsp_position(loc.range.start), decl);
                }
            }
            source.check_unchanged()?;
            if !declarations.is_empty() {
                index.files.insert(path.clone(), declarations);
            }
        }
        Ok(index)
    }

    fn classify(&self, symbol: &mut SymbolSummary) -> Option<String> {
        let loc = &symbol.location;
        let declaration = self
            .files
            .get(&loc.document_path)?
            .get(&to_lsp_position(loc.range.start))?;
        // A derive is indexed under its public name at the implementing fn.
        let name = symbol
            .name
            .rsplit_once(" (alias for ")
            .and_then(|(_, original)| original.strip_suffix(')'))
            .unwrap_or(&symbol.name);
        if symbol.kind != "function"
            || (!declaration.derive && declaration.name != name.trim_start_matches("r#"))
        {
            return None;
        }
        symbol.kind = "macro".into();
        declaration.doc.clone()
    }
}

pub(super) fn classify_candidates(rows: &mut [OutlineSymbol], text: &str) {
    let starts = line_starts(text);
    for entry in rows {
        if entry.symbol.kind == "function"
            && header(text, &starts, entry)
                .and_then(|prefix| declaration(prefix, &entry.symbol.name))
                .is_some()
        {
            entry.symbol.kind = "macro".into();
        }
    }
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect()
}

fn header<'a>(text: &'a str, starts: &[usize], entry: &OutlineSymbol) -> Option<&'a str> {
    let offset = |pos: TextPosition| {
        let line = pos.line as usize;
        let at = starts.get(line)?.checked_add(pos.character as usize)?;
        (at < starts.get(line + 1).copied().unwrap_or(usize::MAX)).then_some(at)
    };
    let start = offset(entry.range.start)?;
    let name = &entry.symbol.location.range;
    let at = offset(name.start)?;
    let end = offset(name.end)?;
    let spelling = text.get(at..end)?.trim_start_matches("r#");
    if spelling != entry.symbol.name.trim_start_matches("r#") {
        return None;
    }
    text.get(start..at)
}

// Workers survive many requests. With span-locations, proc-macro2 keeps
// every parsed input on the thread until the spans are invalidated.
// Finish consuming the previous stream before starting another parse.
pub(super) fn tokens(text: &str) -> Result<TokenStream, proc_macro2::LexError> {
    proc_macro2::extra::invalidate_current_thread_spans();
    text.parse()
}

fn declaration(header: &str, name: &str) -> Option<Declaration> {
    if !header.contains("macro") {
        return None;
    }
    // Tokenize just the prefix selected by the analyzer. Comments, string
    // literals, attribute arguments and invocation bodies cannot define a macro.
    let tokens = tokens(header).ok()?.into_iter().collect::<Vec<_>>();
    let mut derive = false;
    match tokens.as_slice() {
        [.., TokenTree::Ident(word), TokenTree::Punct(bang)]
            if word == "macro_rules" && bang.as_char() == '!' => {}
        [.., TokenTree::Ident(word)] if word == "macro" => {}
        [.., TokenTree::Ident(word)] if word == "fn" => {
            let attr = tokens.iter().find_map(|token| {
                let TokenTree::Group(attr) = token else {
                    return None;
                };
                if attr.delimiter() != Delimiter::Bracket {
                    return None;
                }
                match attr.stream().into_iter().next()? {
                    TokenTree::Ident(id)
                        if id == "proc_macro"
                            || id == "proc_macro_attribute"
                            || id == "proc_macro_derive" =>
                    {
                        Some(id)
                    }
                    _ => None,
                }
            })?;
            derive = attr == "proc_macro_derive";
        }
        _ => return None,
    }
    let doc = header
        .lines()
        .map(str::trim)
        .filter_map(|s| s.strip_prefix("///").or_else(|| s.strip_prefix("/**")))
        .map(|s| s.trim_end_matches("*/").trim())
        .find(|s| !s.is_empty())
        .map(|s| s.chars().take(MAX_DOC_CHARS).collect());
    Some(Declaration {
        name: name.trim_start_matches("r#").to_owned(),
        derive,
        doc,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn function(name: &str, line: u32) -> SymbolSummary {
        SymbolSummary {
            name: name.into(),
            kind: "function".into(),
            container_name: None,
            location: DocumentLocation {
                document_path: "src/lib.rs".into(),
                range: normalize_range(Range::new(
                    Position::new(line, 3),
                    Position::new(line, 3 + name.len() as u32),
                )),
            },
        }
    }

    #[test]
    fn unknown_depth_is_incomplete_even_when_filtering_removes_every_row() {
        let symbol = function("run", 2);
        let mut rows = vec![OutlineSymbol {
            range: symbol.location.range.clone(),
            symbol,
            detail: None,
            depth: None,
        }];
        let filter: OutlineFilter = serde_json::from_value(serde_json::json!({"depth":0})).unwrap();
        let incomplete = filter.retain(&mut rows).unwrap();
        let (data, page) = Page::default().items(rows).unwrap();
        let result = Listing {
            result: Paged::new(data, page),
            incomplete,
        };
        assert_eq!(
            serde_json::json!(result.compact(&View::default())),
            serde_json::json!({"data":[], "incomplete":true})
        );
    }

    #[test]
    fn declaration_tokens_distinguish_macros_from_examples_and_attributes() {
        for prefix in [
            "macro_rules /* note */ ! ",
            "pub(crate) macro ",
            "#[proc_macro] pub fn ",
            "#[proc_macro_attribute]\npub fn ",
            "#[proc_macro_derive(Thing, attributes(extra))] pub fn ",
        ] {
            assert!(declaration(prefix, "item").is_some(), "{prefix}");
        }
        for prefix in [
            "/// macro_rules! not_a_declaration\nfn ",
            "#[doc = \"#[proc_macro]\"] fn ",
            "#[proc_macro_helper] fn ",
            "#[cfg_attr(test, proc_macro)] fn ",
            "fn /* macro_rules! */ ",
        ] {
            assert!(declaration(prefix, "item").is_none(), "{prefix}");
        }
    }

    #[test]
    fn derive_name_can_differ_only_at_the_declared_function() {
        let mut index = MacroIndex::default();
        let file = index.files.entry("src/lib.rs".into()).or_default();
        file.insert(
            Position::new(1, 3),
            declaration("#[proc_macro_derive(Item)] pub fn ", "derive_item").unwrap(),
        );
        file.insert(
            Position::new(2, 3),
            declaration("macro_rules! ", "other").unwrap(),
        );
        for (line, expected) in [(1, "macro"), (2, "function"), (3, "function")] {
            let mut item = function("Item", line);
            index.classify(&mut item);
            assert_eq!(item.kind, expected);
        }
    }

    #[test]
    fn raw_names_and_displayed_aliases_keep_the_definition_kind() {
        let mut index = MacroIndex::default();
        index.files.entry("src/lib.rs".into()).or_default().insert(
            Position::new(1, 3),
            declaration("macro_rules! ", "r#type").unwrap(),
        );
        for name in ["type", "r#type", "alias (alias for type)"] {
            let mut item = function(name, 1);
            index.classify(&mut item);
            assert_eq!(item.kind, "macro");
        }
    }

    #[test]
    fn rank_keeps_literal_hits_and_pages_stable_across_reordered_responses() {
        let mut rows = vec![
            function("end_number", 2),
            function("string_enum", 7),
            function("enum", 3),
            function("string_enum", 4),
            function("string_enum", 7),
        ];
        rank(&mut rows, "enum");
        assert_eq!(
            rows.iter()
                .map(|row| row.location.range.start.line)
                .collect::<Vec<_>>(),
            [3, 4, 7, 2]
        );
        let expected = rows.clone();
        rows.reverse();
        rank(&mut rows, "enum");
        assert_eq!(rows, expected);
    }
}
