use super::*;
use snapshot::{fingerprint, validate_ranges};

impl RustAnalyzerMcpServer {
    pub(super) async fn actions(
        &self,
        input: ActionsInput,
        action_id: Option<String>,
    ) -> Result<CallToolResult, ErrorData> {
        let ActionsInput {
            target,
            range,
            page,
        } = input;
        let path = checked_document_path(target.document_path)?;
        let range = to_lsp_range(range);
        let op = if action_id.is_some() {
            "resolve_code_action"
        } else {
            "code_actions"
        };
        self.query(target.workspace_root, op, move |s| {
            require(s, "codeActionProvider")?;
            let doc = Snapshot::capture(s, &path, target.expected_version)?;
            validate_ranges(&doc.text, [range])?;
            let dispatched = SystemTime::now();
            let actions: Option<Vec<Value>> = s.typed_request("textDocument/codeAction", json!({
                "textDocument":doc.id, "range":range, "context":{"diagnostics":[]}
            }))?;
            let actions = actions.unwrap_or_default();
            // Relist at resolve time instead of accepting opaque LSP data or
            // retaining per-client state. Only the analyzer can supply an action.
            let revision = doc.fingerprint();
            let mut items = Vec::new();
            for action in actions {
                let id = format!("{:016x}", fingerprint((revision, range, &action)));
                if let Some(requested) = &action_id {
                    if *requested == id {
                        return resolve(s, &doc, action, page, dispatched);
                    }
                } else {
                    items.push(summary(&action, id)?);
                }
            }
            if action_id.is_some() {
                return Err(invalid("unknown or stale action_id, list code actions again"));
            }
            doc.check_unchanged()?;
            let (items, page) = page.items(items)?;
            Ok(json!({"data":{"source":doc.source(), "version":doc.version, "items":items}, "page":page}))
        }).await
    }
}

fn summary(action: &Value, id: String) -> QueryResult<Value> {
    let title = action["title"]
        .as_str()
        .ok_or_else(|| protocol("missing code action title"))?;
    let lazy = action["edit"].is_null() && !action["data"].is_null();
    let disabled = if !action["disabled"].is_null() {
        Some("disabled by analyzer")
    } else if !lazy && action["edit"].is_null() {
        Some("no previewable edit")
    } else {
        None
    };
    let mut item = json!({
        "title":title, "kind":action["kind"], "lazy":lazy, "has_command":!action["command"].is_null()
    });
    match disabled {
        Some(reason) => item["disabled"] = json!(reason),
        None => item["action_id"] = json!(id),
    }
    Ok(item)
}

fn resolve(
    s: &WorkspaceSession,
    doc: &Snapshot<'_>,
    mut action: Value,
    page: Page,
    dispatched: SystemTime,
) -> QueryResult {
    if !action["disabled"].is_null() {
        return Err(unsupported("disabled action cannot be resolved"));
    }
    let has_command = !action["command"].is_null();
    if action["edit"].is_null() {
        if action["data"].is_null() {
            return Err(unsupported("commands cannot be previewed"));
        }
        require(s, "codeActionProvider.resolveProvider")?;
        if let Some(obj) = action.as_object_mut() {
            obj.remove("command");
        }
        action = s.request("codeAction/resolve", action)?;
    }
    if !action["disabled"].is_null() || action["edit"].is_null() {
        return Err(unsupported(
            "action did not produce a previewable workspace edit",
        ));
    }
    let mut result = preview::edits(s, doc, action["edit"].take(), &[], page, dispatched)?;
    result["data"]["has_command"] = json!(has_command || !action["command"].is_null());
    Ok(result)
}

pub(super) fn validate_selections(text: &str, selections: &mut [Range]) -> QueryResult<()> {
    // MatchFinder silently drops zero-length selections. An entirely empty
    // set would unexpectedly turn a local query into a workspace search.
    if selections.iter().any(|range| range.start == range.end) {
        return Err(invalid("SSR selections cannot be empty ranges"));
    }
    selections.sort_by_key(|range| range.start);
    validate_ranges(text, selections.iter().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_and_opaque_resolve_data_never_reach_the_client() {
        let action =
            json!({"title":"import", "command":{"arguments":["private"]}, "data":{"id":"private"}});
        let item = summary(&action, "abc".into()).unwrap();
        assert_eq!(item["action_id"], "abc");
        assert_eq!(item["lazy"], true);
        assert_eq!(item["has_command"], true);
        assert!(!item.to_string().contains("private"));
        for action in [
            json!({"title":"command", "command":"example"}),
            json!({"title":"action", "disabled":{"reason":"unavailable"}, "edit":{}}),
        ] {
            let item = summary(&action, "abc".into()).unwrap();
            assert!(item.get("action_id").is_none());
            assert!(item.get("disabled").is_some());
        }
        assert!(summary(&Value::Null, "abc".into()).is_err());
    }
}
