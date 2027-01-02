use super::{Object, View};
use serde_json::{Value, json};
use std::collections::BTreeMap;

impl View {
    pub(in crate::mcp_server) fn render(&self, result: &mut Value, document: Option<&str>) {
        let Some(body) = result.as_object_mut() else {
            return;
        };
        metadata(body);
        match self.tool.as_str() {
            "diagnostics" => diagnostics(body, document),
            "read_symbol" | "code_actions" | "resolve_code_action" | "ssr" => {
                if let Some(data) = body.get_mut("data").and_then(Value::as_object_mut) {
                    saved(data);
                    if self.tool == "read_symbol" {
                        data.remove("document_path");
                        if self.named {
                            data.remove("symbol");
                        }
                    }
                }
            }
            "references" => references(body),
            "call_hierarchy" => calls(body),
            "document_symbols" => outline(body, document),
            "workspace_symbols" | "related_tests" => {
                for row in rows(body) {
                    symbol(row, None);
                }
            }
            "batch" => {
                for item in rows(body) {
                    metadata(item);
                    locations(item);
                }
            }
            "definitions" | "type_definitions" | "implementations" => locations(body),
            _ => {}
        }
    }
}

fn metadata(body: &mut Object) {
    if body.get("execution") == Some(&json!({"progress_phase":"completed"})) {
        body.remove("execution");
    }
    if let Some(page) = body.get("page")
        && (page.is_null() || (page["truncated"] == false && page["next_offset"].is_null()))
    {
        body.remove("page");
    }
}

fn saved(data: &mut Object) {
    if data.get("source").and_then(Value::as_str) == Some("saved")
        && data.get("version").is_some_and(Value::is_null)
    {
        data.remove("source");
        data.remove("version");
    }
}

fn rows(body: &mut Object) -> impl Iterator<Item = &mut Object> {
    body.get_mut("data")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
}

fn location(value: &Value) -> Option<String> {
    Some(format!(
        "{}>{}",
        value["document_path"].as_str()?,
        value["range"].as_str()?
    ))
}

fn locations(body: &mut Object) {
    if let Some(Value::Array(items)) = body.get_mut("data") {
        for item in items {
            if let Some(loc) = location(item) {
                *item = Value::String(loc);
            }
        }
    }
}

fn rename(row: &mut Object, old: &str, new: &str) {
    if let Some(value) = row.remove(old)
        && !value.is_null()
    {
        row.insert(new.into(), value);
    }
}

fn outline(body: &mut Object, document: Option<&str>) {
    let mut parents = BTreeMap::new();
    for row in rows(body) {
        symbol(row, document);
        row.remove("range");
        row.remove("detail");
        if let Some(depth) = row.get("depth").and_then(Value::as_u64) {
            // A partial page can start in the middle of a nested declaration.
            parents.retain(|level, _| *level < depth);
            if depth == 0 {
                row.remove("depth");
            } else if parents.get(&(depth - 1)) == row.get("parent") {
                row.remove("parent");
            }
            parents.insert(depth, row["name"].clone());
        }
    }
}

fn symbol(row: &mut Object, document: Option<&str>) {
    rename(row, "container_name", "parent");
    if let Some(Value::String(kind)) = row.get_mut("kind") {
        match kind.as_str() {
            "function" => *kind = "fn".into(),
            "module" => *kind = "mod".into(),
            "constant" => *kind = "const".into(),
            "variable" => *kind = "var".into(),
            _ => {}
        }
    }
    if let Some(target) = row.remove("location") {
        if document.is_some()
            && target["document_path"].as_str() == document
            && let Some((start, _)) = target["range"].as_str().and_then(|s| s.split_once('-'))
        {
            row.insert("at".into(), Value::String(start.into()));
        } else if let Some(loc) = location(&target) {
            row.insert("loc".into(), Value::String(loc));
        }
    }
}

fn references(body: &mut Object) {
    let mut files: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for row in rows(body) {
        let Some(Value::String(path)) = row.remove("document_path") else {
            continue;
        };
        let hits = files.entry(path).or_default();
        if let Some(Value::Array(mut entries)) = row.remove("references") {
            for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
                rename(entry, "position", "at");
            }
            hits.append(&mut entries);
        } else if let Some(range) = row.remove("range") {
            hits.push(range);
        }
    }
    let groups = files
        .into_iter()
        .map(|(path, hits)| (path, Value::Array(hits)))
        .collect();
    body.insert("data".into(), Value::Object(groups));
}

fn calls(body: &mut Object) {
    let mut groups: Vec<Value> = Vec::new();
    for edge in rows(body) {
        let (root, peer, side) = if edge["direction"] == "incoming" {
            ("to", "from", "in")
        } else {
            ("from", "to", "out")
        };
        let (Some(Value::Object(mut root)), Some(Value::Object(mut peer))) =
            (edge.remove(root), edge.remove(peer))
        else {
            continue;
        };
        symbol(&mut root, None);
        symbol(&mut peer, None);
        let root = Value::Object(root);
        let index = groups
            .iter()
            .position(|group| group["root"] == root)
            .unwrap_or_else(|| {
                groups.push(json!({"root":root}));
                groups.len() - 1
            });
        let group = &mut groups[index];
        if group[side].is_null() {
            group[side] = json!([]);
        }
        // Sites are in the caller, including for outgoing edges. Keep every
        // chunk on the page when an edge spans multiple analyzer rows.
        peer.insert(
            "sites".into(),
            edge.remove("from_ranges").unwrap_or_else(|| json!([])),
        );
        group[side]
            .as_array_mut()
            .unwrap()
            .push(Value::Object(peer));
    }
    body.insert("data".into(), Value::Array(groups));
    body.remove("direction");
    if body.get("roots_truncated") == Some(&Value::Bool(false)) {
        body.remove("roots_truncated");
        if body.get("prepared").and_then(Value::as_u64) == Some(1) {
            body.remove("prepared");
        }
    }
}

fn diagnostics(body: &mut Object, document: Option<&str>) {
    if let Some(Value::Object(mut report)) = body.remove("data") {
        saved(&mut report);
        if report.get("incomplete_reason").is_some_and(Value::is_null) {
            report.remove("incomplete_reason");
        }
        findings(&mut report, document);
        body.append(&mut report);
    } else if let Some(Value::Array(files)) = body.get_mut("files") {
        for file in files.iter_mut().filter_map(Value::as_object_mut) {
            findings(file, None);
        }
    }
}

fn findings(report: &mut Object, document: Option<&str>) {
    let Some(Value::Array(items)) = report.get_mut("items") else {
        return;
    };
    if items.is_empty() {
        report.remove("items");
        return;
    }
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        if document.is_some() && item.get("document_path").and_then(Value::as_str) == document {
            item.remove("document_path");
        }
        item.retain(|_, field| !field.is_null());
        if let Some(Value::Array(related)) = item.get_mut("related_information") {
            for entry in related.iter_mut().filter_map(Value::as_object_mut) {
                if let Some(loc) = entry.get("location").and_then(location) {
                    entry.remove("location");
                    entry.insert("loc".into(), Value::String(loc));
                }
            }
        }
    }
}
