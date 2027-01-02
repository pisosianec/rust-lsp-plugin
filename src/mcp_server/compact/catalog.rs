//! Adapt rmcp's generated schemas to the two wire views. Work on this router's
//! copy only: the cached schemas also describe the original Rust types.

use super::Object;
use crate::mcp_server::schema;
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::sync::Arc;

pub(in crate::mcp_server) fn describe(tool: &mut Tool) {
    let input = Arc::make_mut(&mut tool.input_schema);
    // Common coordinate, workspace and paging guidance lives in server instructions.
    input.remove("$schema");
    input.remove("title");
    input.remove("description");
    input.entry("type").or_insert(json!("object"));
    input.entry("properties").or_insert(json!({}))["detail"] =
        json!({"type":"string","enum":["compact","full"],"default":"compact"});
    parameters(input);
    if let Some(Value::Object(defs)) = input.get_mut("definitions") {
        for key in ["TextPosition", "TextRange"] {
            if let Some(Value::Object(def)) = defs.get_mut(key) {
                schema::compact_output(def);
            }
        }
        if let Some(Value::Object(item)) = defs.get_mut("Item") {
            parameters(item);
        }
        if let Some(direction) = defs.get_mut("Direction") {
            direction["enum"] = json!(["in", "out", "both", "incoming", "outgoing"]);
        }
    }
    if let Some(schema) = &mut tool.output_schema {
        output(&tool.name, Arc::make_mut(schema));
    }
}

fn parameters(input: &mut Object) {
    let Some(Value::Object(props)) = input.get_mut("properties") else {
        return;
    };
    for key in [
        "workspace_root",
        "document_path",
        "offset",
        "limit",
        "position",
    ] {
        if let Some(Value::Object(field)) = props.get_mut(key) {
            field.remove("description");
        }
    }
    if !props.contains_key("document_path") {
        return;
    }
    let hint = if props.contains_key("position") || props.contains_key("range") {
        "path>position or path>range"
    } else {
        "path"
    };
    props.insert("loc".into(), json!({"type":"string","description":hint}));
    // Keep unrelated requirements (new_name, text, version, etc.) unconditional.
    if let Some(Value::Array(required)) = input.get_mut("required") {
        let selection =
            |key: &Value| matches!(key.as_str(), Some("document_path" | "position" | "range"));
        let legacy: Vec<_> = required
            .iter()
            .filter(|key| selection(key))
            .cloned()
            .collect();
        required.retain(|key| !selection(key));
        if !legacy.is_empty() {
            input.insert("if".into(), json!({"required":["loc"]}));
            input.insert("else".into(), json!({"required":legacy}));
        }
    }
}

fn output(tool: &str, schema: &mut Object) {
    schema::compact_output(schema);
    schema.remove("$schema");
    if let Some(Value::Object(defs)) = schema.get_mut("definitions") {
        for key in [
            "CancellationSummary",
            "ToolProgressPhase",
            "ToolExecutionSummary",
        ] {
            defs.remove(key);
        }
        if tool != "rename_symbol" {
            for key in [
                "WorkspaceChangeSummary",
                "WorkspaceEditSummary",
                "TextEditSummary",
            ] {
                defs.remove(key);
            }
        }
        if let Some(symbol) = defs.get_mut("SymbolSummary") {
            symbol["properties"]["loc"] = json!({"type":"string"});
            symbol["properties"]["parent"] = json!({"type":"string"});
            symbol["required"] = json!(["name", "kind"]);
            symbol["anyOf"] = json!([{"required":["loc"]},{"required":["location"]}]);
        }
        if defs.is_empty() {
            schema.remove("definitions");
        }
    }
    let Some(Value::Object(props)) = schema.get_mut("properties") else {
        return;
    };
    if let Some(execution) = props.get_mut("execution") {
        *execution = json!({"type":"object","required":["progress_phase"]});
    }
    if tool != "rename_symbol" {
        props.remove("workspace_edit");
    }
    if let Some(data) = props.get_mut("data") {
        match tool {
            "definitions" => {
                let full = data["items"].take();
                data["items"] = json!({"anyOf":[{"type":"string"},full]});
            }
            "references" => {
                let full = data.take();
                *data = json!({"anyOf":[{"type":"object","additionalProperties":{
                    "type":"array","items":{"type":["string","object"]}}},full]});
            }
            _ => {}
        }
    }
}
