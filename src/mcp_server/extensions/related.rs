//! Supplement relatedTests with direct references inside analyzer test ranges.

use super::*;
use crate::lsp_client::SessionError;
use crate::lsp_client::rust_analyzer::{Runnable, RunnableArgs};
use std::collections::BTreeSet;

// One runnables request per file, independent of the number of uses in it.
const MAX_FILES: usize = 16;

impl From<Runnable> for RelatedTest {
    fn from(runnable: Runnable) -> Self {
        Self {
            summary: TestSummary {
                label: runnable.label,
                kind: runnable.kind,
            },
            location: runnable.location.map(|link| DocumentLocation {
                document_path: uri_to_path(&link.target_uri),
                range: normalize_range(link.target_selection_range),
            }),
        }
    }
}

pub(super) fn find(
    session: &WorkspaceSession,
    path: &Path,
    position: Position,
) -> Result<Vec<RelatedTest>, WorkspaceSessionError> {
    let mut tests: Vec<_> = session
        .related_tests(path, position)?
        .into_iter()
        .map(|test| RelatedTest::from(test.runnable))
        .collect();
    // Missing optional capabilities must not discard native candidates.
    match supplement(session, path, position, &mut tests) {
        Ok(()) | Err(WorkspaceSessionError::Unsupported(_)) => {}
        Err(WorkspaceSessionError::Session(SessionError::ServerError(e))) if e.code == -32601 => {}
        Err(error) => return Err(error),
    }
    // Distinct generated cases may share one location. Keep their labels
    // and stabilize page boundaries across independent analyzer requests.
    tests.sort_by(|a, b| {
        a.location
            .as_ref()
            .map(navigation::location_key)
            .cmp(&b.location.as_ref().map(navigation::location_key))
            .then_with(|| a.summary.label.cmp(&b.summary.label))
    });
    tests.dedup_by(|a, b| {
        a.location.is_some()
            && a.location == b.location
            && a.summary.label == b.summary.label
            && a.summary.kind == b.summary.kind
    });
    Ok(tests)
}

fn test_path(path: &Path) -> bool {
    path.iter().any(|part| part == "tests")
        || path
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(|stem| stem == "tests" || stem.ends_with("_tests"))
}

fn supplement(
    session: &WorkspaceSession,
    path: &Path,
    position: Position,
    tests: &mut Vec<RelatedTest>,
) -> Result<(), WorkspaceSessionError> {
    require(session, "referencesProvider")?;
    extension(session, "runnables")?;
    let mut files = BTreeMap::<_, BTreeSet<_>>::new();
    for usage in session
        .references(path, position, false)?
        .unwrap_or_default()
    {
        let file = uri_to_path(&usage.uri);
        if file.is_absolute() && file.extension().is_some_and(|ext| ext == "rs") {
            // Give conventional test modules priority over inline tests in large workspaces.
            files
                .entry((!test_path(&file), file))
                .or_default()
                .insert(usage.range.start);
        }
    }
    for ((_, file), uses) in files.into_iter().take(MAX_FILES) {
        for runnable in session.runnables(&file, None)? {
            if includes_reference(&runnable, &file, &uses) {
                tests.push(runnable.into());
            }
        }
    }
    Ok(())
}

fn includes_reference(runnable: &Runnable, file: &Path, uses: &BTreeSet<Position>) -> bool {
    let (RunnableArgs::Cargo(args), Some(link)) = (&runnable.args, &runnable.location) else {
        return false;
    };
    // A module-wide runnable can contain a helper or import. Only select individual tests.
    let range = link.target_range;
    args.cargo_args.first().is_some_and(|arg| arg == "test")
        && args.executable_args.iter().any(|arg| arg == "--exact")
        && uri_to_path(&link.target_uri) == file
        && range.start < range.end
        && uses.range(range.start..range.end).next().is_some()
}
