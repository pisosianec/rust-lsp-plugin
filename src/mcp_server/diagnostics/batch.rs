//! Pull all requested files in one workspace read. Keep only fingerprints
//! between pulls so the number of files does not multiply the snapshot limit.

use super::findings::CompactFinding;
use super::*;
use std::collections::{BTreeMap, HashSet};

#[derive(Serialize, JsonSchema)]
struct Document {
    #[serde(rename = "document_path", serialize_with = "paths::serialize")]
    path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<i32>,
    #[serde(rename = "incomplete_reason", skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
struct File<T> {
    #[serde(flatten)]
    document: Document,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    items: Vec<T>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Batch<T> {
    checked: usize,
    errors: usize,
    reliable: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<File<T>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<PageMetadata>,
}

impl Compact for Batch<Finding> {
    type Output = Batch<CompactFinding>;

    fn compact(self, view: &View) -> Self::Output {
        Batch {
            checked: self.checked,
            errors: self.errors,
            reliable: self.reliable,
            files: self
                .files
                .into_iter()
                .map(|file| File {
                    document: file.document,
                    items: file
                        .items
                        .into_iter()
                        .map(|item| item.compact(view))
                        .collect(),
                })
                .collect(),
            page: self.page.filter(|page| page.truncated),
        }
    }
}

pub(super) fn check(
    session: &WorkspaceSession,
    paths: Vec<PathBuf>,
    filter: Filter,
    page: Page,
) -> QueryResult<Batch<Finding>> {
    require(session, "diagnosticProvider")?;
    let mut seen = HashSet::new();
    let mut requested = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        let id = session.text_document_identifier(path).map_err(at(index))?;
        let path = uri_to_path(&id.uri);
        if seen.insert(identity::root_key(&path)) {
            requested.push((index, path));
        }
    }

    let started = SystemTime::now();
    let revision = session.analysis_revision();
    let mut documents = Vec::new();
    let mut saved = Vec::new();
    let mut errors = 0;
    let mut items = page.item_page()?;
    for (index, path) in requested {
        let doc = Snapshot::capture(session, &path, None).map_err(at(index))?;
        if doc.version.is_none() {
            saved.push((
                index,
                doc.path.clone(),
                snapshot::fingerprint(doc.text.as_ref()),
            ));
        }
        let (mut report, reason) = pull(session, &doc).map_err(at(index))?;
        // Prefer direct reports over related copies. A related document
        // mentioned by several files must contribute its errors only once.
        retain_related(&mut report, &mut seen);
        let result = filter.collect(report, &doc.path).map_err(at(index))?;
        errors += result.errors;
        items.extend(result.items).map_err(at(index))?;
        documents.push(Document {
            path: doc.path,
            version: doc.version,
            reason,
        });
    }
    for (index, path, fingerprint) in saved {
        snapshot::check_secondary(&path, fingerprint, started).map_err(at(index))?;
    }
    if revision.is_none() || revision != session.analysis_revision() {
        for doc in &mut documents {
            doc.reason
                .get_or_insert("no stable analysis revision across the batch");
        }
    }
    group(documents, errors, items)
}

// Keep the original input index even when two paths refer to the same file.
fn at(index: usize) -> impl FnOnce(WorkspaceSessionError) -> WorkspaceSessionError {
    move |mut error| {
        if let WorkspaceSessionError::InvalidInput(message)
        | WorkspaceSessionError::Unsupported(message)
        | WorkspaceSessionError::NotReady(message) = &mut error
        {
            message.push_str(&format!(" (document_paths[{index}])"));
        }
        error
    }
}

fn retain_related(report: &mut DocumentDiagnosticReport, seen: &mut HashSet<PathBuf>) {
    if let DocumentDiagnosticReport::Full(report) = report
        && let Some(related) = &mut report.related_documents
    {
        related.retain(|uri, _| seen.insert(identity::root_key(&uri_to_path(uri))));
    }
}

fn group(
    documents: Vec<Document>,
    errors: usize,
    page: ItemPage<Diagnostic>,
) -> QueryResult<Batch<Finding>> {
    let checked = documents.len();
    let reliable = documents.iter().all(|doc| doc.reason.is_none());
    // Page by diagnostic before grouping. A single noisy file can span pages.
    let (items, metadata) = page.finish()?;
    let mut groups: BTreeMap<PathBuf, Vec<Finding>> = BTreeMap::new();
    for item in items {
        groups
            .entry(item.document_path)
            .or_default()
            .push(item.finding);
    }
    let mut files = Vec::new();
    for doc in documents {
        let items = groups.remove(&doc.path).unwrap_or_default();
        if items.is_empty() && doc.reason.is_none() {
            continue;
        }
        files.push(File {
            document: doc,
            items,
        });
    }
    for (path, items) in groups {
        files.push(File {
            document: Document {
                path,
                version: None,
                reason: None,
            },
            items,
        });
    }
    Ok(Batch {
        checked,
        errors,
        reliable,
        files,
        page: (metadata.offset != 0 || metadata.truncated).then_some(metadata),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(path: &str) -> Document {
        Document {
            path: path.into(),
            version: None,
            reason: None,
        }
    }

    #[test]
    fn unsupported_input_keeps_its_kind_and_original_index() {
        let error = at(2)(unsupported("file too large"));
        assert!(matches!(
            error,
            WorkspaceSessionError::Unsupported(message) if message == "file too large (document_paths[2])"
        ));
    }

    #[test]
    fn empty_batches_have_only_three_fields_and_incomplete_files_stay_visible() {
        let clean = group(
            vec![saved("a.rs"), saved("b.rs")],
            0,
            Page::default().item_page().unwrap(),
        )
        .unwrap();
        assert_eq!(
            json!(clean),
            json!({"checked":2, "errors":0, "reliable":true})
        );
        let mut doc = saved("b.rs");
        doc.reason = Some("disabled");
        let incomplete = group(
            vec![saved("a.rs"), doc],
            0,
            Page::default().item_page().unwrap(),
        )
        .unwrap();
        assert_eq!(
            json!(incomplete),
            json!({
                "checked":2,"errors":0,"reliable":false,
                "files":[{"document_path":"b.rs","incomplete_reason":"disabled"}]
            })
        );
    }

    #[test]
    fn warnings_and_related_documents_are_grouped_without_counting_duplicates() {
        let related = json!({"kind":"full","items":[
            {"message":"problem","severity":1,"range":Range::default()}
        ]});
        let report = json!({
            "kind":"full","items":[{"message":"warning","severity":2,"range":Range::default()}],
            "relatedDocuments":{"file:///also-requested.rs":related,"file:///other.rs":related}
        });
        let mut seen = HashSet::from([identity::root_key(Path::new("/also-requested.rs"))]);
        let filter = Filter {
            severity: None,
            code: None,
            related: None,
        };
        let read = |seen: &mut HashSet<PathBuf>| {
            let mut report = serde_json::from_value(report.clone()).unwrap();
            retain_related(&mut report, seen);
            filter.collect(report, Path::new("main.rs")).unwrap()
        };
        let first = read(&mut seen);
        assert_eq!(first.errors, 1);
        assert_eq!(read(&mut seen).errors, 0);
        let mut page = Page::default().item_page().unwrap();
        page.extend(first.items).unwrap();
        let result = group(
            vec![saved("clean.rs"), saved("main.rs")],
            first.errors,
            page,
        )
        .unwrap();
        let full = json!(result);
        assert_eq!(full["files"][0]["items"][0]["code"], Value::Null);
        assert!(full["files"][0]["items"][0].get("code").is_some());
        let result = json!(result.compact(&View::default()));
        assert!(result["files"][0]["items"][0].get("code").is_none());
        assert_eq!(result["files"].as_array().unwrap().len(), 2);
        assert_eq!(result["files"][0]["document_path"], "main.rs");
        assert_eq!(result["files"][0]["items"][0]["severity"], "warning");
        assert_eq!(result["files"][1]["document_path"], "/other.rs");
        assert!(result.get("page").is_none());
    }
}
