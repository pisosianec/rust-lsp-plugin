use super::*;
use snapshot::{fingerprint, validate_ranges};

pub(super) type ActionList = Paged<DocumentResult<Actions>>;

#[derive(Serialize, JsonSchema)]
pub(super) struct Actions {
    items: Vec<Action>,
}

#[derive(Serialize, JsonSchema)]
struct Action {
    title: String,
    kind: Option<String>,
    lazy: bool,
    has_command: bool,
    #[serde(flatten)]
    availability: Availability,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum Availability {
    Disabled { disabled: &'static str },
    Enabled { action_id: String },
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Resolved {
    has_command: bool,
}

pub(super) struct Available<'a> {
    doc: Snapshot<'a>,
    page: Page,
    dispatched: SystemTime,
    actions: Vec<Value>,
    range: Range,
}

impl RustAnalyzerMcpServer {
    pub(super) async fn actions<T: Compact + Send + 'static>(
        &self,
        root: PathBuf,
        input: ActionsInput,
        op: ToolId,
        select: impl FnOnce(&WorkspaceSession, Available<'_>) -> QueryResult<T> + Send + 'static,
    ) -> Result<CallToolResult, ErrorData> {
        let input::PagedInput { target, page } = input;
        let (path, range) = target.selection.resolve(&root)?;
        let range = to_lsp_range(range);
        self.query(root, op, move |s| {
            require(s, "codeActionProvider")?;
            let doc = Snapshot::capture(s, &path, target.expected_version)?;
            validate_ranges(&doc.text, [range])?;
            let dispatched = SystemTime::now();
            let actions: Option<Vec<Value>> = s.typed_request(
                "textDocument/codeAction",
                json!({
                    "textDocument":doc.id, "range":range, "context":{"diagnostics":[]}
                }),
            )?;
            select(
                s,
                Available {
                    doc,
                    page,
                    dispatched,
                    actions: actions.unwrap_or_default(),
                    range,
                },
            )
        })
        .await
    }
}

impl Available<'_> {
    // Relist at resolve time. Only the analyzer can supply an action, including
    // any opaque resolve data used in its identifier.
    fn identified(
        actions: Vec<Value>,
        revision: u64,
        range: Range,
    ) -> impl Iterator<Item = (String, Value)> {
        actions.into_iter().map(move |action| {
            let id = format!("{:016x}", fingerprint((revision, range, &action)));
            (id, action)
        })
    }

    pub(super) fn list(self) -> QueryResult<ActionList> {
        let items = Self::identified(self.actions, self.doc.fingerprint(), self.range)
            .map(|(id, action)| summary(&action, id))
            .collect::<QueryResult<_>>()?;
        self.doc.check_unchanged()?;
        let (items, page) = self.page.items(items)?;
        Ok(Paged::new(
            DocumentResult {
                snapshot: SnapshotInfo::from(&self.doc),
                result: Actions { items },
            },
            page,
        ))
    }

    pub(super) fn resolve(
        self,
        s: &WorkspaceSession,
        requested: &str,
    ) -> QueryResult<preview::EditPreview<Resolved>> {
        let (_, action) = Self::identified(self.actions, self.doc.fingerprint(), self.range)
            .find(|(id, _)| id == requested)
            .ok_or_else(|| invalid("unknown or stale action_id, list code actions again"))?;
        resolve(s, &self.doc, action, self.page, self.dispatched)
    }
}

fn summary(action: &Value, id: String) -> QueryResult<Action> {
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
    Ok(Action {
        title: title.to_owned(),
        kind: action["kind"].as_str().map(str::to_owned),
        lazy,
        has_command: !action["command"].is_null(),
        availability: match disabled {
            Some(disabled) => Availability::Disabled { disabled },
            None => Availability::Enabled { action_id: id },
        },
    })
}

fn resolve(
    s: &WorkspaceSession,
    doc: &Snapshot<'_>,
    mut action: Value,
    page: Page,
    dispatched: SystemTime,
) -> QueryResult<preview::EditPreview<Resolved>> {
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
    let details = Resolved {
        has_command: has_command || !action["command"].is_null(),
    };
    preview::edits(
        s,
        doc,
        action["edit"].take(),
        &[],
        page,
        dispatched,
        details,
    )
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
        let item = json!(summary(&action, "abc".into()).unwrap());
        assert_eq!(item["action_id"], "abc");
        assert_eq!(item["lazy"], true);
        assert_eq!(item["has_command"], true);
        assert!(!item.to_string().contains("private"));
        for action in [
            json!({"title":"command", "command":"example"}),
            json!({"title":"action", "disabled":{"reason":"unavailable"}, "edit":{}}),
        ] {
            let item = json!(summary(&action, "abc".into()).unwrap());
            assert!(item.get("action_id").is_none());
            assert!(item.get("disabled").is_some());
        }
        assert!(summary(&Value::Null, "abc".into()).is_err());
    }
}
