//! The DOT dialect emitted by rust-analyzer's view_crate_graph.

use super::{BTreeMap, WorkspaceSessionError, protocol};
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct Crate {
    id: u32,
    name: String,
    dependencies: Vec<u32>,
}

pub(super) fn parse(dot: &str) -> Result<Vec<Crate>, WorkspaceSessionError> {
    parse_graph(dot).ok_or_else(|| protocol("unexpected crate graph format, request format=dot"))
}

fn parse_graph(dot: &str) -> Option<Vec<Crate>> {
    let body = dot
        .trim()
        .strip_prefix("digraph rust_analyzer_crate_graph {")?
        .strip_suffix('}')?;
    let mut crates = BTreeMap::new();
    for line in body.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let (id, attrs) = line.strip_prefix('_')?.split_once('[')?;
        if let Some((from, to)) = id.split_once(" -> _") {
            let to = to.parse().ok()?;
            if attrs != "label=\"\"];" || !crates.contains_key(&to) {
                return None;
            }
            let node: &mut Crate = crates.get_mut(&from.parse::<u32>().ok()?)?;
            node.dependencies.push(to);
        } else {
            let id = id.parse().ok()?;
            let label = attrs
                .strip_prefix("label=\"")?
                .strip_suffix("\"][shape=\"box\"];")?;
            let node = Crate {
                id,
                name: decode_label(label)?,
                dependencies: Vec::new(),
            };
            if crates.insert(id, node).is_some() {
                return None;
            }
        }
    }
    for node in crates.values_mut() {
        node.dependencies.sort_unstable();
        node.dependencies.dedup();
    }
    Some(crates.into_values().collect())
}

// The dot crate escapes non-ASCII characters with Rust's \u{...} syntax.
fn decode_label(mut label: &str) -> Option<String> {
    let mut name = String::new();
    while let Some((before, after)) = label.split_once('\\') {
        name.push_str(before);
        if let Some(unicode) = after.strip_prefix("u{") {
            let (scalar, rest) = unicode.split_once('}')?;
            name.push(char::from_u32(u32::from_str_radix(scalar, 16).ok()?)?);
            label = rest;
        } else {
            let escape = after.chars().next()?;
            name.push(match escape {
                '\\' | '"' | '\'' => escape,
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                _ => return None,
            });
            label = &after[escape.len_utf8()..];
        }
    }
    name.push_str(label);
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_distinct_crates_and_directed_dependencies() {
        let graph = parse(
            r#"digraph rust_analyzer_crate_graph {
            _1025[label="b\u{e5}se"][shape="box"];
            _1024[label="b\u{e5}se"][shape="box"];
            _1025 -> _1024[label=""];
        }"#,
        )
        .unwrap();
        assert_eq!(graph.len(), 2);
        assert_eq!(graph[0].name, "båse");
        assert_eq!(graph[1].name, graph[0].name);
        assert_eq!(graph[0].id, 1024);
        assert!(graph[0].dependencies.is_empty());
        assert_eq!(graph[1].dependencies, [1024]);
    }

    #[test]
    fn rejects_unknown_dialects_or_dangling_edges_instead_of_silently_dropping_data() {
        assert!(
            parse("digraph rust_analyzer_crate_graph {}")
                .unwrap()
                .is_empty()
        );
        assert!(parse("unknown graph").is_err());
        assert!(
            parse(
                r#"digraph rust_analyzer_crate_graph {
            _0[label="node"][shape="box"];
            _0 -> _1[label=""];
        }"#
            )
            .is_err()
        );
    }
}
