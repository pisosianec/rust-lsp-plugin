//! MCP wire views. Normalize inputs before dispatch and group only the returned
//! page, keeping analyzer requests, cursor units and workspace edits unchanged.

mod catalog;
mod render;
#[cfg(test)]
mod tests;

use super::{CallToolRequestParam, ServerError, paths};
pub(super) use catalog::describe;
use serde_json::{Map, Value};
use std::path::PathBuf;

type Object = Map<String, Value>;

pub(super) struct View {
    pub(super) tool: String,
    pub(super) full: bool,
    pub(super) document: Option<String>,
    named: bool,
}

impl View {
    pub(super) fn parse(
        request: &mut CallToolRequestParam,
    ) -> Result<(Option<PathBuf>, Self), ServerError> {
        let tool = request.name.to_string();
        let mut full = false;
        let mut named = false;
        if let Some(args) = request.arguments.as_mut() {
            if let Some(detail) = args.remove("detail") {
                full = match detail.as_str() {
                    Some("compact") => false,
                    Some("full") => true,
                    _ => return Err(ServerError::invalid_input("detail must be compact or full")),
                };
            }
            expand(&tool, args)?;
            named = args.get("symbol").is_some_and(Value::is_string);
            if tool == "call_hierarchy"
                && let Some(Value::String(dir)) = args.get_mut("direction")
            {
                match dir.as_str() {
                    "in" => *dir = "incoming".into(),
                    "out" => *dir = "outgoing".into(),
                    _ => {}
                }
            }
            if tool == "batch"
                && let Some(Value::Array(items)) = args.get_mut("items")
            {
                if !(1..=32).contains(&items.len()) {
                    return Err(ServerError::invalid_input("expected 1–32 batch items"));
                }
                for item in items.iter_mut().filter_map(Value::as_object_mut) {
                    if item.contains_key("detail") {
                        return Err(ServerError::invalid_input("set detail on the whole batch"));
                    }
                    expand("batch_item", item)?;
                }
            }
        }
        let root = paths::resolve_request(request)?;
        let document = request
            .arguments
            .as_ref()
            .and_then(|a| a.get("document_path"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok((
            root,
            Self {
                tool,
                full,
                document,
                named,
            },
        ))
    }
}

// Split at the last separator so locations from paths containing '>' round-trip.
// Keep document_path available for literal file names without coordinates.
fn expand(tool: &str, args: &mut Object) -> Result<(), ServerError> {
    let Some(loc) = args.remove("loc") else {
        return Ok(());
    };
    let loc = loc
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ServerError::invalid_input("expected a nonempty loc string"))?;
    if args.contains_key("document_path") || args.contains_key("document_paths") {
        return Err(ServerError::invalid_input(
            "use loc or document_path(s), not both",
        ));
    }
    let field = match tool {
        "code_actions" | "resolve_code_action" => Some("range"),
        "definitions" | "type_definitions" | "implementations" | "references" | "rename_symbol"
        | "hover" | "batch_item" | "read_symbol" | "call_hierarchy" | "related_tests"
        | "expand_macro" | "view_hir" | "view_mir" | "ssr" => Some("position"),
        "open_document" | "change_document" | "replace_document" | "close_document"
        | "view_syntax_tree" | "document_symbols" | "analyzer_status" | "diagnostics" => None,
        _ => return Err(ServerError::invalid_input("this tool does not accept loc")),
    };
    let path = if let Some((path, point)) = loc.rsplit_once('>') {
        let field = field.ok_or_else(|| ServerError::invalid_input("expected a file path only"))?;
        if path.is_empty()
            || point.is_empty()
            || args.contains_key("position")
            || args.contains_key("range")
        {
            return Err(ServerError::invalid_input(
                "supply a path and one selection",
            ));
        }
        let value = if field == "range" && !point.contains('-') {
            format!("{point}-{point}")
        } else {
            point.to_owned()
        };
        // The existing TextPosition/TextRange deserializers validate the suffix.
        args.insert(field.into(), Value::String(value));
        path
    } else {
        loc
    };
    args.insert("document_path".into(), Value::String(path.into()));
    Ok(())
}
