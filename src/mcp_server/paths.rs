//! Only the MCP boundary uses workspace-relative paths. The analyzer, shared
//! registry and edit validation always operate on absolute paths.

use super::*;
use serde_json::Value;
use std::path::Component;

pub(super) async fn resolve_request(
    request: &mut CallToolRequestParam,
) -> Result<Option<PathBuf>, ServerError> {
    let Some(args) = &mut request.arguments else {
        return Ok(None);
    };
    let Some(root) = args.get("workspace_root").and_then(Value::as_str) else {
        return Ok(None);
    };
    // Resolve symlinks off the async worker and route the same canonical
    // directory even if the original link changes during the call.
    let supplied = PathBuf::from(root);
    let root = tokio::task::spawn_blocking(move || normalize_workspace_root(&supplied))
        .await
        .map_err(|_| ServerError::internal("workspace path lookup interrupted"))??;
    let root = identity::root_key(&root);
    args.insert("workspace_root".into(), serde_json::json!(root));
    resolve(&root, args.get_mut("document_path"))?;
    if let Some(Value::Array(items)) = args.get_mut("items") {
        for item in items {
            resolve(&root, item.get_mut("document_path"))?;
        }
    }
    Ok(Some(root))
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

fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = identity::root_key(path);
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

fn project(root: &Path, value: &mut Value) -> bool {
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

pub(super) fn relativize_result(
    root: &Path,
    batch: bool,
    result: &mut Result<CallToolResult, ErrorData>,
) -> Result<(), ServerError> {
    match result {
        Ok(result) => {
            if let Some(data) = &mut result.structured_content
                && project(root, data)
            {
                // The single JSON text fallback must agree with structuredContent.
                let text = data.to_string();
                // A sibling path with many parent components can grow.
                let budget = if batch {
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
            if let Some(data) = &mut error.data {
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

    #[tokio::test]
    async fn paths_round_trip_through_nested_results_and_batch_inputs() {
        let base = identity::root_key(Path::new(env!("CARGO_MANIFEST_DIR")));
        let root = base.join("src");
        let mut result = json!({
            "data":[{"document_path":root.join("a b/тест.rs")}],
            "changes":[{"old_path":base.join("tests/a.rs"),"new_path":root.join("b.rs")}],
            "text":root
        });
        assert!(project(&root, &mut result));
        assert_eq!(result["data"][0]["document_path"], "a b/тест.rs");
        assert_eq!(result["changes"][0]["old_path"], "../tests/a.rs");
        assert_eq!(result["changes"][0]["new_path"], "b.rs");
        assert_eq!(result["text"], json!(root));
        let mut request: CallToolRequestParam = serde_json::from_value(json!({
            "name":"batch","arguments":{"workspace_root":root,"items":result["data"]}
        }))
        .unwrap();
        let root = resolve_request(&mut request).await.unwrap().unwrap();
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
            relative(root, Path::new("c:/repo/src/lib.rs")).as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(relative(root, Path::new("d:/other.rs")), None);
        let share = Path::new(r"\\?\UNC\server\share\repo");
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
