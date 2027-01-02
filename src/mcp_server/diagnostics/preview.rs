//! Decode only the subset we can preview faithfully. A permissive TextEdit
//! decoder would discard snippet markers or confirmation annotations.

use super::*;
use lsp_types::OptionalVersionedTextDocumentIdentifier;
use snapshot::{fingerprint, validate_ranges};

// Every extra document needs a VFS comparison. Bound the work before requesting
// any files, including for a workspace-wide SSR with a very small output page.
const MAX_PREVIEW_FILES: usize = 64;
const MAX_PREVIEW_EDITS: usize = 8192;
const MAX_PREVIEW_BYTES: usize = 4 * 1024 * 1024;

pub(super) type EditPreview<T> = Paged<DocumentResult<Preview<T>>>;

#[derive(Serialize, JsonSchema)]
pub(super) struct Ssr {
    pub parse_only: bool,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Preview<T> {
    items: Vec<VersionedEdit>,
    preview_only: bool,
    preview_id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    limitations: Vec<&'static str>,
    #[serde(flatten)]
    details: T,
}

#[derive(Serialize, JsonSchema)]
struct VersionedEdit {
    #[serde(serialize_with = "paths::serialize")]
    document_path: PathBuf,
    version: Option<i32>,
    #[serde(flatten)]
    edit: TextEditSummary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Edit {
    range: Range,
    new_text: String,
    insert_text_format: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DocumentEdits {
    text_document: OptionalVersionedTextDocumentIdentifier,
    edits: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProposedEdit {
    changes: Option<BTreeMap<String, Vec<Edit>>>,
    document_changes: Option<Vec<DocumentEdits>>,
}

fn decode(edit: Value) -> QueryResult<BTreeMap<PathBuf, DocumentEdits>> {
    let edit: ProposedEdit = serde_json::from_value(edit).map_err(|_| {
        unsupported("expected plain text edits without annotations or file operations")
    })?;
    let changes = match (edit.changes, edit.document_changes) {
        (None, Some(changes)) => changes,
        (Some(changes), None) => changes
            .into_iter()
            .map(|(uri, edits)| {
                Ok(DocumentEdits {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        uri: uri
                            .parse()
                            .map_err(|_| protocol("invalid workspace edit URI"))?,
                        version: None,
                    },
                    edits,
                })
            })
            .collect::<QueryResult<_>>()?,
        (None, None) => vec![],
        (Some(_), Some(_)) => return Err(protocol("ambiguous workspace edit representations")),
    };
    if changes.len() > MAX_PREVIEW_FILES {
        return Err(unsupported(
            "preview exceeds 64 files, narrow the selection",
        ));
    }
    let mut by_path = BTreeMap::new();
    let mut remaining_edits = MAX_PREVIEW_EDITS;
    let mut remaining_bytes = MAX_PREVIEW_BYTES;
    for change in changes {
        let uri = &change.text_document.uri;
        let path = uri_to_path(uri);
        if !uri.as_str().starts_with("file://")
            || !path.is_absolute()
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(unsupported("edits must target absolute file URIs"));
        }
        remaining_edits = remaining_edits
            .checked_sub(change.edits.len())
            .ok_or_else(|| unsupported("preview exceeds 8192 edits, narrow the selection"))?;
        // The normalized preview repeats the target path for each edit.
        for edit in &change.edits {
            remaining_bytes = remaining_bytes
                .checked_sub(path.as_os_str().len() + edit.new_text.len())
                .ok_or_else(|| unsupported("preview paths and replacements exceed 4 MiB"))?;
        }
        if by_path.insert(path, change).is_some() {
            return Err(unsupported(
                "multiple sequential edits for the same document",
            ));
        }
    }
    Ok(by_path)
}

fn validate(
    change: &mut DocumentEdits,
    doc: &Snapshot<'_>,
    mut selections: &[Range],
) -> QueryResult<()> {
    let expected = change.text_document.version;
    if expected.is_some() && expected != doc.version {
        return Err(not_ready("stale document version in workspace edit"));
    }
    // Stable sorting preserves LSP order for several insertions at one point.
    change.edits.sort_by_key(|edit| edit.range.start);
    validate_ranges(&doc.text, change.edits.iter().map(|edit| edit.range))
        .map_err(|_| protocol("overlapping or invalid UTF-8 ranges in workspace edit"))?;
    let restricted = !selections.is_empty();
    for edit in &change.edits {
        if edit.insert_text_format.is_some_and(|format| format != 1) {
            return Err(unsupported(
                "snippet edits cannot be previewed as plain text",
            ));
        }
        let range = edit.range;
        if restricted {
            while let Some((selection, rest)) = selections.split_first() {
                if selection.end >= range.end {
                    break;
                }
                selections = rest;
            }
            if selections
                .first()
                .is_none_or(|selection| selection.start > range.start)
            {
                return Err(protocol("SSR edit is outside the requested selections"));
            }
        }
    }
    Ok(())
}

pub(super) fn edits<T>(
    s: &WorkspaceSession,
    primary: &Snapshot<'_>,
    edit: Value,
    selections: &[Range],
    page: Page,
    dispatched: SystemTime,
    details: T,
) -> QueryResult<EditPreview<T>> {
    let mut items = Vec::new();
    let mut has_saved_secondary = false;
    let mut revisions = BTreeMap::new();
    let root = identity::root_key(s.workspace_root());
    for (path, mut change) in decode(edit)? {
        let normalized = identity::root_key(&path);
        if normalized != identity::root_key(&primary.path) && !normalized.starts_with(&root) {
            return Err(unsupported("workspace edit targets an external file"));
        }
        let canonical = uri_to_path(&s.text_document_identifier(&path)?.uri);
        let other = if canonical == primary.path {
            None
        } else {
            if !selections.is_empty() {
                return Err(protocol("SSR edit is outside the selected file"));
            }
            if !identity::root_key(&canonical).starts_with(&root) {
                return Err(unsupported("workspace edit targets an external file"));
            }
            Some(Snapshot::capture(s, &canonical, None)?)
        };
        let doc = other.as_ref().unwrap_or(primary);
        // Drop secondary text after validation, retaining only a compact
        // revision for rechecking every saved target before returning.
        let revision = (doc.version, fingerprint(doc.text.as_ref()));
        if revisions.insert(doc.path.clone(), revision).is_some() {
            return Err(unsupported("multiple aliases for one edited file"));
        }
        validate(&mut change, doc, selections)?;
        for edit in change.edits {
            items.push(VersionedEdit {
                document_path: path.clone(),
                version: doc.version,
                edit: TextEditSummary {
                    range: normalize_range(edit.range),
                    new_text: edit.new_text,
                },
            });
        }
    }
    for (path, (version, revision)) in &revisions {
        if version.is_none() && path != &primary.path {
            snapshot::check_secondary(path, *revision, dispatched)?;
            has_saved_secondary = true;
        }
    }
    primary.check_unchanged()?;
    // Keep IDs stable across pages and the transition from JSON to typed edits.
    let normalized = items
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| protocol("invalid preview edit"))?;
    let preview_id = format!(
        "{:016x}",
        fingerprint((primary.fingerprint(), revisions, normalized))
    );
    let (items, page) = page.items(items)?;
    let mut limitations = Vec::new();
    if has_saved_secondary {
        limitations.push("Secondary saved files have no LSP version. Text and timestamps were verified after dispatch. Recheck before applying.");
    }
    Ok(Paged::new(
        DocumentResult {
            snapshot: SnapshotInfo::from(primary),
            result: Preview {
                items,
                preview_only: true,
                preview_id,
                limitations,
                details,
            },
        },
        page,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "file:///D:/workspace/main.rs";

    fn edit(start: u32, end: u32) -> Value {
        json!({"range":Range::new(Position::new(0, start), Position::new(0, end)), "newText":"x"})
    }

    fn check(edits: Vec<Value>, version: i32, selections: &[Range]) -> QueryResult<()> {
        let mut change = serde_json::from_value(json!({
            "textDocument":{"uri":URI,"version":version}, "edits":edits
        }))
        .unwrap();
        let doc = Snapshot {
            text: "abc🦀".into(),
            version: Some(1),
            path: PathBuf::from("main.rs"),
            id: lsp_types::TextDocumentIdentifier::new(URI.parse().unwrap()),
        };
        validate(&mut change, &doc, selections)
    }

    #[test]
    fn preview_validation_is_atomic_and_uses_utf8_bytes() {
        for edits in [
            vec![edit(1, 3), edit(0, 2)],
            vec![edit(0, 3), edit(1, 1)],
            vec![edit(0, 0), edit(3, 4)],
            vec![edit(0, 8)],
            vec![edit(2, 1)],
        ] {
            assert!(check(edits, 1, &[]).is_err());
        }
        assert!(check(vec![edit(0, 3)], 0, &[]).is_err());
        assert!(check(vec![edit(3, 7), edit(0, 3)], 1, &[]).is_ok());
        assert!(check(vec![edit(0, 0), edit(0, 0), edit(0, 3)], 1, &[]).is_ok());
        let selection = Range::new(Position::new(0, 1), Position::new(0, 3));
        assert!(check(vec![edit(0, 1)], 1, &[selection]).is_err());
        assert!(check(vec![edit(1, 3)], 1, &[selection]).is_ok());
        let other = Range::new(Position::new(0, 3), Position::new(0, 7));
        assert!(check(vec![edit(3, 7), edit(1, 3)], 1, &[selection, other]).is_ok());
        assert!(check(vec![edit(1, 7)], 1, &[selection, other]).is_err());
        let mut snippet = edit(0, 1);
        snippet["insertTextFormat"] = json!(2);
        assert!(check(vec![snippet], 1, &[]).is_err());
    }

    #[test]
    fn preview_budgets_cover_the_entire_edit_before_pagination() {
        let max_files = (0..MAX_PREVIEW_FILES)
            .map(|i| (format!("file:///D:/workspace/{i}.rs"), vec![edit(0, 0)]))
            .collect::<BTreeMap<_, _>>();
        assert!(decode(json!({"changes":max_files})).is_ok());
        let mut large = edit(0, 0);
        let path_bytes = uri_to_path(&URI.parse().unwrap()).as_os_str().len();
        large["newText"] = json!("x".repeat(MAX_PREVIEW_BYTES - path_bytes));
        assert!(decode(json!({"changes":{(URI):[large]}})).is_ok());
        large["newText"] = json!("x".repeat(MAX_PREVIEW_BYTES - path_bytes + 1));
        assert!(decode(json!({"changes":{(URI):[large]}})).is_err());
        assert!(decode(json!({"changes":{(URI):vec![edit(0, 0); MAX_PREVIEW_EDITS]}})).is_ok());
        assert!(
            decode(json!({"changes":{(URI):vec![edit(0, 0); MAX_PREVIEW_EDITS + 1]}})).is_err()
        );
    }

    #[test]
    fn workspace_edits_allow_multiple_files_but_no_unsupported_operations() {
        let other = "file:///D:/workspace/other.rs";
        let changes = json!({(URI):[edit(0, 1)], (other):[edit(0, 0)]});
        assert_eq!(decode(json!({"changes":changes})).unwrap().len(), 2);
        let doc = |uri| json!({"textDocument":{"uri":uri, "version":null}, "edits":[edit(0, 1)]});
        assert_eq!(
            decode(json!({"documentChanges":[doc(URI),doc(other)]}))
                .unwrap()
                .len(),
            2
        );
        let mut annotated = edit(0, 1);
        annotated["annotationId"] = json!("needs-confirmation");
        for invalid in [
            json!({"changes":changes,"documentChanges":[]}),
            json!({"changes":{(URI):[annotated]}}),
            json!({"documentChanges":[doc(URI),doc(URI)]}),
            json!({"documentChanges":[doc(URI),{"kind":"rename","oldUri":URI,"newUri":other}]}),
            json!({"documentChanges":[doc("untitled:example")]}),
            json!({"documentChanges":[doc("file:///D:/workspace/../outside.rs")]}),
            json!({"documentChanges":vec![doc(URI); MAX_PREVIEW_FILES + 1]}),
            json!({"unsupported":[]}),
        ] {
            assert!(decode(invalid).is_err());
        }
    }
}
