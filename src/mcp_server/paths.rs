//! Only the MCP boundary uses workspace-relative paths. The analyzer, shared
//! registry and edit validation always operate on absolute paths.

use super::*;
use serde_json::Value;
use std::cell::OnceCell;
use std::path::Component;

tokio::task_local! {
    // Concurrent calls through one connection may target different workspaces.
    // Record the registry's canonical root inside this call's admission budget.
    static RESPONSE_ROOT: OnceCell<PathBuf>;
}

pub(super) fn record_root(root: &Path) {
    let _ = RESPONSE_ROOT.try_with(|slot| {
        slot.get_or_init(|| root.to_owned());
    });
}

pub(super) async fn respond(
    requested: Option<PathBuf>,
    view: compact::View,
    call: impl Future<Output = Result<CallToolResult, ErrorData>>,
) -> Result<CallToolResult, ErrorData> {
    RESPONSE_ROOT
        .scope(OnceCell::new(), async {
            let mut result = call.await;
            RESPONSE_ROOT.with(|slot| {
                let roots = slot
                    .get()
                    .zip(requested.as_deref())
                    .map(|(canonical, requested)| Roots {
                        canonical,
                        requested,
                    });
                present_result(roots, &view, &mut result)?;
                result
            })
        })
        .await
}

pub(super) fn resolve_request(
    request: &mut CallToolRequestParam,
) -> Result<Option<PathBuf>, ServerError> {
    let Some(args) = &mut request.arguments else {
        return Ok(None);
    };
    let Some(root) = args.get("workspace_root").and_then(Value::as_str) else {
        return Ok(None);
    };
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err(ServerError::invalid_input(
            "workspace root must be an absolute path",
        ));
    }
    resolve(&root, args.get_mut("document_path"))?;
    if request.name == "diagnostics"
        && let Some(Value::Array(paths)) = args.get_mut("document_paths")
    {
        // Bound the list before expanding the root into each entry.
        if !(1..=diagnostics::MAX_DOCUMENTS).contains(&paths.len()) {
            return Err(ServerError::invalid_input("expected 1-32 document paths"));
        }
        for path in paths {
            resolve(&root, Some(path))?;
        }
    }
    if let Some(Value::Array(items)) = args.get_mut("items") {
        for item in items {
            resolve(&root, item.get_mut("document_path"))?;
        }
    }
    Ok(Some(identity::root_key(&root)))
}

fn resolve(root: &Path, field: Option<&mut Value>) -> Result<(), ServerError> {
    let Some(Value::String(value)) = field else {
        return Ok(());
    };
    let path = Path::new(value);
    if !path.is_absolute() {
        // Drive-relative and rooted Windows paths depend on process state.
        if value.is_empty()
            || path.has_root()
            || matches!(path.components().next(), Some(Component::Prefix(_)))
        {
            return Err(ServerError::invalid_input(
                "expected a workspace-relative or absolute document path",
            ));
        }
        *value = root.join(path).to_string_lossy().into_owned();
    }
    Ok(())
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

fn project(root: Roots<'_>, value: &mut Value) -> bool {
    let mut changed = false;
    match value {
        Value::Object(fields) => {
            for (key, field) in fields {
                if matches!(
                    key.as_str(),
                    "document_path" | "path" | "old_path" | "new_path"
                ) && let Value::String(path) = field
                    && let Some(short) = relative(root, Path::new(path))
                {
                    *path = short;
                    changed = true;
                } else {
                    changed |= project(root, field);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                changed |= project(root, item);
            }
        }
        _ => {}
    }
    changed
}

fn present_result(
    root: Option<Roots<'_>>,
    view: &compact::View,
    result: &mut Result<CallToolResult, ErrorData>,
) -> Result<(), ServerError> {
    match result {
        Ok(result) => {
            if let Some(data) = &mut result.structured_content {
                let changed = root.is_some_and(|root| project(root, data));
                if !view.full {
                    let document = view.document.as_deref();
                    let short = root.and_then(|r| relative(r, Path::new(document?)));
                    view.render(data, short.as_deref().or(document));
                } else if !changed {
                    return Ok(());
                }
                // The single JSON text fallback must agree with structuredContent.
                let text = data.to_string();
                // A sibling path with many parent components can grow.
                let budget = if view.tool == "batch" {
                    384 * 1024
                } else {
                    query::RESPONSE_BUDGET
                };
                if text.len() > budget {
                    return Err(ServerError::invalid_input(
                        "relative paths exceed response budget, request a smaller page or batch",
                    ));
                }
                result.content = vec![rmcp::model::Content::text(text)];
            }
        }
        Err(error) => {
            if let (Some(root), Some(data)) = (root, &mut error.data) {
                project(root, data);
            }
        }
    }
    Ok(())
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

    #[test]
    fn diagnostics_resolves_every_input_and_bounds_the_list_before_expanding_it() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let input = |paths: Value| {
            serde_json::from_value::<CallToolRequestParam>(json!({
                "name":"diagnostics","arguments":{"workspace_root":root,"document_paths":paths}
            }))
            .unwrap()
        };
        let mut valid = input(json!(["src/a.rs", root.join("b.rs")]));
        resolve_request(&mut valid).unwrap();
        assert_eq!(
            valid.arguments.unwrap()["document_paths"],
            json!([root.join("src/a.rs"), root.join("b.rs")])
        );
        for paths in [json!([]), json!([""]), json!(vec!["x.rs"; 33])] {
            assert!(resolve_request(&mut input(paths)).is_err());
        }
    }

    #[test]
    fn paths_round_trip_through_nested_results_and_batch_inputs() {
        let base = identity::root_key(Path::new(env!("CARGO_MANIFEST_DIR")));
        let root = base.join("src");
        let mut result = json!({
            "data":[{"document_path":root.join("a b/тест.rs")}],
            "changes":[{"old_path":base.join("tests/a.rs"),"new_path":root.join("b.rs")}],
            "text":root
        });
        assert!(project(direct(&root), &mut result));
        assert_eq!(result["data"][0]["document_path"], "a b/тест.rs");
        assert_eq!(result["changes"][0]["old_path"], "../tests/a.rs");
        assert_eq!(result["changes"][0]["new_path"], "b.rs");
        assert_eq!(result["text"], json!(root));
        let mut request: CallToolRequestParam = serde_json::from_value(json!({
            "name":"batch","arguments":{"workspace_root":root,"items":result["data"]}
        }))
        .unwrap();
        resolve_request(&mut request).unwrap();
        assert_eq!(
            request.arguments.unwrap()["items"][0]["document_path"],
            json!(root.join("a b/тест.rs"))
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
            assert!(resolve(root, Some(&mut json!(path))).is_err());
        }
    }
}
