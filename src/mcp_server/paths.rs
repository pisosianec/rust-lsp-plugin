//! Only the MCP boundary uses workspace-relative paths. The analyzer, shared
//! registry and edit validation always operate on absolute paths.

use super::*;
use input::Detail;
use serde::Serializer;
use std::cell::{Cell, OnceCell};
use std::path::Component;

tokio::task_local! {
    // The registry can canonicalize a junction only after admission. Requests on
    // the same connection may finish out of order and use different roots.
    static RESPONSE: View;
}

#[derive(Default)]
pub(super) struct View {
    requested: OnceCell<PathBuf>,
    canonical: OnceCell<PathBuf>,
    document: OnceCell<PathBuf>,
    named: Cell<bool>,
    detail: Cell<Detail>,
    tool: Option<ToolId>,
}

impl View {
    #[cfg(test)]
    pub(super) fn for_document(path: PathBuf) -> Self {
        Self {
            document: OnceCell::from(path),
            ..Default::default()
        }
    }

    pub(super) fn named(&self) -> bool {
        self.named.get()
    }

    pub(super) fn detail(&self) -> Detail {
        self.detail.get()
    }

    pub(super) fn budget(&self) -> usize {
        self.tool
            .map_or(query::RESPONSE_BUDGET, ToolId::response_budget)
    }

    fn relative(&self, path: &Path) -> Option<String> {
        relative(
            Roots {
                canonical: self.canonical.get()?,
                requested: self.requested.get()?,
            },
            path,
        )
    }

    pub(super) fn path(&self, path: &Path) -> String {
        self.relative(path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    pub(super) fn is_document(&self, path: &Path) -> bool {
        self.document
            .get()
            .is_some_and(|doc| doc == path || self.path(doc) == self.path(path))
    }

    pub(super) fn loc(&self, location: &DocumentLocation) -> String {
        format!(
            "{}>{}",
            self.path(&location.document_path),
            String::from(location.range.clone())
        )
    }
}

pub(super) fn with_view<T>(f: impl FnOnce(&View) -> T) -> T {
    RESPONSE.with(f)
}

pub(super) fn begin(root: Option<&Path>, detail: Detail) {
    let _ = RESPONSE.try_with(|view| {
        if let Some(root) = root {
            view.requested.get_or_init(|| identity::root_key(root));
        }
        view.detail.set(detail);
    });
}

pub(super) fn record_root(root: &Path) {
    let _ = RESPONSE.try_with(|view| {
        view.canonical.get_or_init(|| root.to_owned());
    });
}

pub(super) fn record_document(path: &Path) {
    let _ = RESPONSE.try_with(|view| {
        view.document.get_or_init(|| path.to_owned());
    });
}

pub(super) fn record_named(named: bool) {
    let _ = RESPONSE.try_with(|view| view.named.set(named));
}

// Only fields annotated as paths participate. Paging and fingerprints run
// on the blocking analyzer thread, outside the response task's scope.
pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    if let Ok(Some(short)) = RESPONSE.try_with(|view| view.relative(path)) {
        serializer.serialize_str(&short)
    } else {
        serde::Serialize::serialize(path, serializer)
    }
}

pub(super) async fn respond(
    tool: ToolId,
    call: impl Future<Output = Result<CallToolResult, ErrorData>>,
) -> Result<CallToolResult, ErrorData> {
    RESPONSE
        .scope(
            View {
                tool: Some(tool),
                ..Default::default()
            },
            async {
                let mut result = call.await;
                if let Err(error) = &mut result
                    && let Some(path) = error
                        .data
                        .as_mut()
                        .and_then(|data| data.get_mut("details"))
                        .and_then(|details| details.get_mut("document_path"))
                    && let Some(short) = path
                        .as_str()
                        .and_then(|path| with_view(|v| v.relative(Path::new(path))))
                {
                    *path = short.into();
                }
                result
            },
        )
        .await
}

pub(super) fn resolve(root: &Path, path: PathBuf) -> Result<PathBuf, ServerError> {
    if path.is_absolute() {
        return checked_document_path(path);
    }
    // Drive-relative and rooted Windows paths depend on process state.
    if path.as_os_str().is_empty()
        || path.has_root()
        || matches!(path.components().next(), Some(Component::Prefix(_)))
    {
        return Err(ServerError::invalid_input(
            "expected a workspace-relative or absolute document path",
        ));
    }
    checked_document_path(root.join(path))
}

#[derive(Clone, Copy)]
struct Roots<'a> {
    canonical: &'a Path,
    requested: &'a Path,
}

fn relative(roots: Roots<'_>, path: &Path) -> Option<String> {
    let path = identity::root_key(path);
    // An echoed input may use the junction spelling. A parent of the real
    // workspace need not be a parent of the junction, even on the same drive.
    let root = if roots.requested == roots.canonical {
        roots.canonical
    } else {
        // A junction can be inside its own target. Strip the longest match
        // so echoing the path never adds another copy of the link name.
        [roots.requested, roots.canonical]
            .into_iter()
            .filter(|base| path.starts_with(base))
            .max_by_key(|base| base.as_os_str().len())?
    };
    let mut base = root.components();
    let mut target = path.components();
    if !path.is_absolute() || base.next() != target.next() {
        return None;
    }
    while let (Some(a), Some(b)) = (base.clone().next(), target.clone().next()) {
        if a != b {
            break;
        }
        base.next();
        target.next();
    }
    let mut parts = vec![".."; base.count()];
    parts.extend(target.map(|part| part.as_os_str().to_str().expect("JSON paths are UTF-8")));
    Some(if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn direct(root: &Path) -> Roots<'_> {
        Roots {
            canonical: root,
            requested: root,
        }
    }

    #[test]
    fn aliased_roots_keep_local_paths_short_without_rebasing_external_files() {
        let base = identity::root_key(Path::new(env!("CARGO_MANIFEST_DIR")));
        let canonical = base.join("real");
        let requested = base.join("alias");
        let roots = Roots {
            canonical: &canonical,
            requested: &requested,
        };
        for root in [&canonical, &requested] {
            assert_eq!(
                relative(roots, &root.join("src/lib.rs")).as_deref(),
                Some("src/lib.rs")
            );
        }
        assert_eq!(relative(roots, &base.join("other/lib.rs")), None);
        let nested = canonical.join("link");
        let roots = Roots {
            canonical: &canonical,
            requested: &nested,
        };
        assert_eq!(
            relative(roots, &nested.join("src/lib.rs")).as_deref(),
            Some("src/lib.rs")
        );
    }

    #[tokio::test]
    async fn typed_paths_round_trip_without_rewriting_editor_text() {
        let base = identity::root_key(Path::new(env!("CARGO_MANIFEST_DIR")));
        let root = base.join("src");
        let change = WorkspaceChangeSummary::RenameFile {
            old_path: base.join("tests/a.rs"),
            new_path: root.join("a b/тест.rs"),
        };
        let result = respond(ToolId::RenameSymbol, async {
            begin(Some(&root), Detail::Compact);
            record_root(&root);
            output::completed(output::RenamePreview {
                data: RenameSummary {
                    new_name: root.display().to_string(),
                },
                workspace_edit: Some(WorkspaceEditSummary {
                    changes: vec![change],
                }),
            })
        })
        .await
        .unwrap();
        let body = result.structured_content.unwrap();
        let change = &body["workspace_edit"]["changes"][0];
        assert_eq!(change["old_path"], "../tests/a.rs");
        assert_eq!(change["new_path"], "a b/тест.rs");
        assert_eq!(body["data"]["new_name"], json!(root));
        assert_eq!(
            resolve(&root, change["new_path"].as_str().unwrap().into()).unwrap(),
            root.join("a b/тест.rs")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_volumes_and_share_boundaries_are_preserved() {
        let root = Path::new(r"\\?\C:\repo");
        assert_eq!(
            relative(direct(root), Path::new("c:/repo/src/lib.rs")).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(relative(direct(root), Path::new("d:/other.rs")), None);
        let share = direct(Path::new(r"\\?\UNC\server\share\repo"));
        assert_eq!(
            relative(share, Path::new("//SERVER/Share/repo/file")).as_deref(),
            Some("file")
        );
        assert_eq!(relative(share, Path::new("//server/other/repo/file")), None);
        for path in [r"C:relative.rs", r"\file.rs"] {
            assert!(resolve(root, path.into()).is_err());
        }
    }
}
