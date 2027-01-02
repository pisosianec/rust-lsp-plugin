//! Supplement the analyzer's crate-wide index with semantically verified impl heads.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

// These bound work per request independently of the result page. Each tree is
// dropped before fetching the next one. A tree can dwarf its source by 40x.
const MAX_FILES: usize = 64;
const MAX_TREE_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOTAL_TREE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHECKS: usize = 256;

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Mode {
    #[default]
    Fast,
    Extended,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Matches<T> {
    #[serde(flatten)]
    locations: Paged<Vec<T>>,
    #[serde(flatten)]
    coverage: Coverage,
}

#[derive(Serialize, JsonSchema)]
struct Coverage {
    mode: Mode,
    fast_count: usize,
    potentially_incomplete: bool,
    limitations: BTreeSet<&'static str>,
    files_examined: usize,
    candidates_checked: usize,
}

impl Compact for Matches<DocumentLocation> {
    type Output = Matches<String>;

    fn compact(self, view: &View) -> Self::Output {
        Matches {
            locations: self.locations.compact(view),
            coverage: self.coverage,
        }
    }
}

fn unique(mut locations: Vec<DocumentLocation>) -> Vec<DocumentLocation> {
    locations.sort_unstable_by(|a, b| location_key(a).cmp(&location_key(b)));
    locations.dedup();
    locations
}

fn standard(
    s: &WorkspaceSession,
    path: &Path,
    position: Position,
) -> ResultOf<Vec<DocumentLocation>> {
    let response =
        s.request_typed::<request::GotoImplementation>(goto_params(s, path, position)?)?;
    Ok(unique(normalize_definitions(response)))
}

pub(super) fn find(
    s: &WorkspaceSession,
    path: &Path,
    position: Position,
    mode: Mode,
    page: Page,
) -> ResultOf<Matches<DocumentLocation>> {
    require(s, "implementationProvider")?;
    let mut locations = standard(s, path, position)?;
    let fast_count = locations.len();
    let mut scan = Scan::default();
    match mode {
        Mode::Fast => {
            scan.limitations
                .insert("The analyzer index may omit block-local implementations.");
        }
        Mode::Extended => {
            scan.extend(s, path, position, &locations)?;
            locations.append(&mut scan.extra);
            locations = unique(locations);
        }
    }
    let (data, page) = page.items(locations)?;
    Ok(Matches {
        locations: Paged::new(data, page),
        coverage: Coverage {
            mode,
            fast_count,
            potentially_incomplete: true,
            limitations: scan.limitations,
            files_examined: scan.files,
            candidates_checked: scan.checked,
        },
    })
}

#[derive(Default)]
struct Scan {
    files: usize,
    tree_bytes: usize,
    checked: usize,
    extra: Vec<DocumentLocation>,
    limitations: BTreeSet<&'static str>,
}

impl Scan {
    fn extend(
        &mut self,
        s: &WorkspaceSession,
        path: &Path,
        position: Position,
        fast: &[DocumentLocation],
    ) -> ResultOf<()> {
        require(s, "definitionProvider")?;
        require(s, "referencesProvider")?;
        extension(s, "viewSyntaxTree")?;
        let definitions = unique(normalize_definitions(s.goto_definition(path, position)?));
        let [target] = definitions.as_slice() else {
            self.limitations
                .insert("No unique declaration. Only standard results are available.");
            return Ok(());
        };
        if !target.document_path.is_absolute() {
            self.limitations
                .insert("The declaration has no file location.");
            return Ok(());
        }
        let declaration = to_lsp_position(target.range.start);
        let Some(file) = self.read_file(s, &target.document_path)? else {
            return Ok(());
        };
        let Some(kind) = file.declarations.get(&declaration).copied() else {
            self.limitations
                .insert("Only source traits and named types support extended search.");
            return Ok(());
        };
        self.limitations.insert(
            "Only direct paths in referenced files are checked. Macros, aliases in other files, inactive configurations and unresolved code may affect results.",
        );

        // An imported alias may be absent from references even when go-to-definition
        // on that alias resolves correctly. Check other heads in each file too.
        let mut references: BTreeMap<PathBuf, BTreeSet<Position>> = BTreeMap::new();
        for location in s
            .references(&target.document_path, declaration, false)?
            .unwrap_or_default()
        {
            let file = uri_to_path(&location.uri);
            if file.is_absolute() {
                references
                    .entry(file)
                    .or_default()
                    .insert(location.range.start);
            }
        }
        let local = references.remove(&target.document_path).unwrap_or_default();
        let search = Search {
            s,
            target,
            kind,
            fast,
        };
        self.check_file(&search, &target.document_path, file, &local)?;
        for (path, positions) in references {
            if self.files >= MAX_FILES
                || self.tree_bytes >= MAX_TOTAL_TREE_BYTES
                || self.checked >= MAX_CHECKS
            {
                self.limitations.insert("Search budget exhausted.");
                break;
            }
            if let Some(file) = self.read_file(s, &path)? {
                self.check_file(&search, &path, file, &positions)?;
            }
        }
        Ok(())
    }

    fn read_file(&mut self, s: &WorkspaceSession, path: &Path) -> ResultOf<Option<File>> {
        let tree = s.view_syntax_tree(path)?;
        self.files += 1;
        self.tree_bytes += tree.len();
        if tree.len() > MAX_TREE_BYTES || self.tree_bytes > MAX_TOTAL_TREE_BYTES {
            self.limitations.insert("Syntax tree size limit reached.");
            return Ok(None);
        }
        let file = File::parse(&tree);
        if file.is_none() {
            self.limitations
                .insert("Skipped an incompatible or excessively nested syntax tree.");
        }
        Ok(file)
    }

    fn check_file(
        &mut self,
        search: &Search<'_>,
        path: &Path,
        mut file: File,
        references: &BTreeSet<Position>,
    ) -> ResultOf<()> {
        let Search {
            s,
            target,
            kind,
            fast,
        } = *search;
        file.heads
            .sort_by_key(|head| !head.name(kind).is_some_and(|p| references.contains(&p)));
        for head in file.heads {
            let Some(position) = head.name(kind) else {
                continue;
            };
            if head.covered_by(fast, path) {
                continue;
            }
            if self.checked >= MAX_CHECKS {
                self.limitations.insert("Search budget exhausted.");
                break;
            }
            self.checked += 1;
            let resolved = unique(normalize_definitions(s.goto_definition(path, position)?));
            let [definition] = resolved.as_slice() else {
                continue;
            };
            if definition != target {
                // Allow a same-file type alias only when its own *outer* path
                // resolves directly to the nominal target. Never unwrap bounds.
                if kind != Target::Type || definition.document_path != path {
                    continue;
                }
                let Some(alias) = file.aliases.get(&to_lsp_position(definition.range.start)) else {
                    continue;
                };
                let resolved = unique(normalize_definitions(s.goto_definition(path, *alias)?));
                if resolved.as_slice() != std::slice::from_ref(target) {
                    continue;
                }
            }
            if !head.confirmed(s, kind, path)? {
                self.limitations
                    .insert("Skipped an unconfirmed or unresolved implementation.");
                continue;
            }
            self.extra.push(DocumentLocation {
                document_path: path.to_owned(),
                range: normalize_range(head.self_type),
            });
        }
        Ok(())
    }
}

struct Search<'a> {
    s: &'a WorkspaceSession,
    target: &'a DocumentLocation,
    kind: Target,
    fast: &'a [DocumentLocation],
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Target {
    Trait,
    Type,
}

struct ImplHead {
    whole: Range,
    trait_name: Option<Position>,
    type_name: Option<Position>,
    self_type: Range,
    attributed: bool,
}

impl ImplHead {
    fn confirmed(&self, s: &WorkspaceSession, kind: Target, path: &Path) -> ResultOf<bool> {
        let opposite = match kind {
            Target::Trait => self.type_name,
            Target::Type => self.trait_name,
        };
        let Some(position) = opposite else {
            // An inherent impl has no second symbol. Wrapped or macro-generated
            // receiver types are outside the scope of this supplementary pass.
            return Ok(kind == Target::Type && !self.attributed);
        };
        if self.attributed {
            // Even inside a disabled #[cfg] module or function the analyzer may
            // resolve both names. Require a reverse match for these candidates.
            return Ok(self.covered_by(&standard(s, path, position)?, path));
        }
        let definitions = unique(normalize_definitions(s.goto_definition(path, position)?));
        Ok(definitions.len() == 1)
    }

    fn name(&self, kind: Target) -> Option<Position> {
        match kind {
            Target::Trait => self.trait_name,
            Target::Type => self.type_name,
        }
    }

    fn covered_by(&self, sorted: &[DocumentLocation], path: &Path) -> bool {
        [self.self_type, self.whole].iter().any(|range| {
            sorted
                .binary_search_by(|location| {
                    location_key(location).cmp(&(path, range.start, range.end))
                })
                .is_ok()
        })
    }
}

#[derive(Default)]
struct File {
    declarations: BTreeMap<Position, Target>,
    aliases: BTreeMap<Position, Position>,
    heads: Vec<ImplHead>,
}

impl File {
    fn parse(tree: &str) -> Option<Self> {
        let root: Node<'_> = serde_json::from_str(tree).ok()?;
        if root.kind != "SOURCE_FILE" {
            return None;
        }
        let mut file = Self::default();
        file.collect(&root, false);
        Some(file)
    }

    fn collect(&mut self, node: &Node<'_>, attributed: bool) {
        let attributed = attributed || node.child("ATTR").is_some();
        match node.kind {
            // Never treat macro input or Rust examples parsed inside string
            // tokens as source declarations.
            "TOKEN_TREE" | "MACRO_CALL" | "MACRO_RULES" | "MACRO_DEF" | "ERROR" => return,
            "TRAIT" | "STRUCT" | "ENUM" | "UNION" | "TYPE_ALIAS" => {
                if let Some(name) = node.child("NAME") {
                    let kind = if node.kind == "TRAIT" {
                        Target::Trait
                    } else {
                        Target::Type
                    };
                    self.declarations.insert(name.range().start, kind);
                    if node.kind == "TYPE_ALIAS"
                        && let Some(path) = node.child("PATH_TYPE").and_then(Node::path_name)
                    {
                        self.aliases.insert(name.range().start, path);
                    }
                }
            }
            "IMPL" => self.heads.extend(node.impl_head(attributed)),
            _ => {}
        }
        for child in &node.children {
            if child.tag == "Node" {
                self.collect(child, attributed);
            }
        }
    }
}

// viewSyntaxTree positions are [byte offset, zero-based line, UTF-8 byte column].
#[derive(Deserialize)]
struct Node<'a> {
    #[serde(rename = "type")]
    tag: &'a str,
    kind: &'a str,
    start: [u32; 3],
    end: [u32; 3],
    #[serde(default, borrow)]
    children: Vec<Node<'a>>,
}

impl Node<'_> {
    fn range(&self) -> Range {
        Range::new(
            Position::new(self.start[1], self.start[2]),
            Position::new(self.end[1], self.end[2]),
        )
    }

    fn child(&self, kind: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.kind == kind)
    }

    // A qualified path is nested on the left. The direct segment on the
    // outer PATH is its final name, outside any generic arguments.
    fn path_name(&self) -> Option<Position> {
        if self.kind != "PATH_TYPE" {
            return None;
        }
        Some(
            self.child("PATH")?
                .child("PATH_SEGMENT")?
                .child("NAME_REF")?
                .range()
                .start,
        )
    }

    fn impl_head(&self, attributed: bool) -> Option<ImplHead> {
        self.child("ASSOC_ITEM_LIST")?;
        if self.child("BANG").is_some() || self.child("ERROR").is_some() {
            return None;
        }
        let mut types = self
            .children
            .iter()
            .filter(|node| node.kind.ends_with("_TYPE"));
        let first = types.next()?;
        let (trait_name, self_type) = if let Some(separator) = self.child("FOR_KW") {
            let receiver = types.next()?;
            if first.range().end > separator.range().start
                || separator.range().end > receiver.range().start
            {
                return None;
            }
            (Some(first.path_name()?), receiver)
        } else {
            (None, first)
        };
        Some(ImplHead {
            whole: self.range(),
            trait_name,
            type_name: self_type.path_name(),
            self_type: self_type.range(),
            attributed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn node(kind: &str, col: u32, children: Vec<Value>) -> Value {
        json!({
            "type":"Node", "kind":kind,
            "start":[100 + col, 2, col], "end":[101 + col, 2, col + 1],
            "children":children
        })
    }

    fn path(col: u32) -> Value {
        let prefix = node(
            "PATH",
            col,
            vec![node(
                "PATH_SEGMENT",
                col,
                vec![node("NAME_REF", col, vec![])],
            )],
        );
        let last = node(
            "PATH_SEGMENT",
            col + 3,
            vec![
                node("NAME_REF", col + 3, vec![]),
                node(
                    "GENERIC_ARG_LIST",
                    col + 4,
                    vec![node("NAME_REF", col + 5, vec![])],
                ),
            ],
        );
        node(
            "PATH_TYPE",
            col,
            vec![node("PATH", col, vec![prefix, last])],
        )
    }

    #[test]
    fn only_direct_impl_names_are_candidates_including_inside_functions() {
        let bound = node("TYPE_BOUND_LIST", 3, vec![path(4)]);
        let head = node(
            "IMPL",
            0,
            vec![
                node("GENERIC_PARAM_LIST", 1, vec![bound.clone()]),
                path(12),
                node("FOR_KW", 21, vec![]),
                path(25),
                node("WHERE_CLAUSE", 34, vec![bound.clone()]),
                node("ASSOC_ITEM_LIST", 48, vec![bound]),
            ],
        );
        let mut literal = node("STRING", 1, vec![head.clone()]);
        literal["type"] = json!("Token");
        let mut negative = head.clone();
        negative["children"]
            .as_array_mut()
            .unwrap()
            .push(node("BANG", 11, vec![]));
        let tree = node(
            "SOURCE_FILE",
            0,
            vec![
                node("TRAIT", 0, vec![node("NAME", 6, vec![])]),
                node("MACRO_CALL", 1, vec![head.clone()]),
                literal,
                negative,
                node(
                    "FN",
                    0,
                    vec![node("ATTR", 0, vec![]), node("BLOCK_EXPR", 0, vec![head])],
                ),
                node(
                    "IMPL",
                    0,
                    vec![path(9), node("ASSOC_ITEM_LIST", 22, vec![])],
                ),
            ],
        );
        let file = File::parse(&tree.to_string()).unwrap();
        assert_eq!(file.heads.len(), 2);
        assert!(file.declarations[&Position::new(2, 6)] == Target::Trait);
        assert_eq!(file.heads[0].trait_name, Some(Position::new(2, 15)));
        assert_eq!(file.heads[0].type_name, Some(Position::new(2, 28)));
        assert_eq!(file.heads[0].self_type.start, Position::new(2, 25));
        assert!(file.heads[0].attributed);
        assert_eq!(file.heads[1].trait_name, None);
        assert!(!file.heads[1].attributed);
    }

    #[test]
    fn aliases_are_not_inferred_from_bounds_or_wrapped_types() {
        let tree = node(
            "SOURCE_FILE",
            0,
            vec![
                node("TYPE_ALIAS", 1, vec![node("NAME", 6, vec![]), path(10)]),
                node(
                    "TYPE_ALIAS",
                    20,
                    vec![
                        node("NAME", 25, vec![]),
                        node("REF_TYPE", 31, vec![path(32)]),
                    ],
                ),
                node(
                    "TYPE_ALIAS",
                    40,
                    vec![
                        node("NAME", 45, vec![]),
                        node("TYPE_BOUND_LIST", 50, vec![path(51)]),
                    ],
                ),
            ],
        );
        let file = File::parse(&tree.to_string()).unwrap();
        assert_eq!(file.aliases.len(), 1);
        assert_eq!(file.aliases[&Position::new(2, 6)], Position::new(2, 13));
        assert!(File::parse("old syntax tree").is_none());
        assert!(File::parse(&node("UNKNOWN", 0, vec![]).to_string()).is_none());
    }

    #[test]
    fn both_impl_range_and_receiver_range_prevent_duplicates() {
        let span = |n| Range::new(Position::new(n, 0), Position::new(n, 3));
        let head = ImplHead {
            whole: span(1),
            trait_name: None,
            type_name: None,
            self_type: span(2),
            attributed: false,
        };
        let path = Path::new("a.rs");
        let location = |n| DocumentLocation {
            document_path: path.into(),
            range: normalize_range(span(n)),
        };
        let fast = unique(vec![location(3), location(2), location(2)]);
        assert_eq!(fast.len(), 2);
        assert!(head.covered_by(&fast, path));
        assert!(head.covered_by(&[location(1)], path));
        assert!(!head.covered_by(&fast, Path::new("b.rs")));
        assert!(!head.covered_by(&[location(3)], path));
    }
}
