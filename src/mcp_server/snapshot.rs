//! Bind a sequence of analyzer queries to the saved or private source being read.

use super::query::*;
use super::*;
use lsp_types::TextDocumentIdentifier;
use std::borrow::Cow;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::time::SystemTime;

type QueryResult<T> = Result<T, WorkspaceSessionError>;

const MAX_SAVED_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Snapshot<'a> {
    pub(super) id: TextDocumentIdentifier,
    pub(super) path: PathBuf,
    pub(super) text: Cow<'a, str>,
    pub(super) version: Option<i32>,
}

impl<'a> Snapshot<'a> {
    pub(super) fn capture(
        s: &'a WorkspaceSession,
        path: &Path,
        expected: Option<i32>,
    ) -> QueryResult<Self> {
        let source = Self::local(s, path, expected)?;
        source.verify(s)?;
        Ok(source)
    }

    // A local prefilter may reject a file without an RPC. Always verify the
    // source before interpreting offsets from the analyzer.
    pub(super) fn local(
        s: &'a WorkspaceSession,
        path: &Path,
        expected: Option<i32>,
    ) -> QueryResult<Self> {
        let id = s.text_document_identifier(path)?;
        let open = s.document(path)?;
        let version = open.map(|doc| doc.version());
        if expected.is_some() && expected != version {
            return Err(invalid(
                "stale document version, inspect the current buffer",
            ));
        }
        let text = match open {
            Some(doc) => Cow::Borrowed(doc.text()),
            None => Cow::Owned(read_saved(path)?),
        };
        Ok(Self {
            path: uri_to_path(&id.uri),
            id,
            text,
            version,
        })
    }

    pub(super) fn verify(&self, s: &WorkspaceSession) -> QueryResult<()> {
        extension(s, "viewFileText")?;
        // A server file watcher can trail a disk write. Compare the actual
        // analyzer snapshot, including after didOpen, without syncing the disk
        // through the shared saved-only analyzer.
        let seen: String = s.typed_request("rust-analyzer/viewFileText", &self.id)?;
        if seen != self.text && seen != self.text.replace("\r\n", "\n") {
            return Err(not_ready("analyzer text differs from the current document"));
        }
        Ok(())
    }

    pub(super) fn check_unchanged(&self) -> QueryResult<()> {
        if self.version.is_none() && read_saved(&self.path)? != self.text {
            return Err(not_ready("saved file changed during the request"));
        }
        Ok(())
    }

    pub(super) fn fingerprint(&self) -> u64 {
        fingerprint((self.id.uri.as_str(), self.version, &self.text))
    }
}

fn read_saved(path: &Path) -> QueryResult<String> {
    if !path.is_file() {
        return Err(invalid("saved document is not a regular file"));
    }
    let file = fs::File::open(path).map_err(|_| invalid("cannot open saved document"))?;
    let meta = file
        .metadata()
        .map_err(|_| invalid("cannot inspect saved document"))?;
    if !meta.is_file() {
        return Err(invalid("saved document is not a regular file"));
    }
    read_limited(file, meta.len())
}

fn read_limited(reader: impl Read, length: u64) -> QueryResult<String> {
    let too_large = || unsupported("saved document exceeds 8 MiB");
    if length > MAX_SAVED_BYTES as u64 {
        return Err(too_large());
    }
    // Probe one extra byte in case the file grows after metadata was read.
    let mut bytes = Vec::with_capacity(length as usize + 1);
    reader
        .take(MAX_SAVED_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid("cannot read saved document"))?;
    if bytes.len() > MAX_SAVED_BYTES {
        return Err(too_large());
    }
    String::from_utf8(bytes).map_err(|_| invalid("saved document is not UTF-8"))
}

pub(super) fn check_secondary(
    path: &Path,
    revision: u64,
    dispatched: SystemTime,
) -> QueryResult<()> {
    let current = fingerprint(read_saved(path)?.as_str());
    let modified = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .map_err(|_| not_ready("cannot verify the modification time of a secondary file"))?;
    if current != revision || modified >= dispatched {
        return Err(not_ready("secondary file may have changed during analysis"));
    }
    Ok(())
}

// A revision hint, never authority to supply an edit or resolve payload.
pub(super) fn fingerprint(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

// Sorted, disjoint ranges let us walk the source once without building a line
// index or rescanning long lines for every edit in a workspace-wide preview.
pub(super) fn validate_ranges(
    text: &str,
    ranges: impl IntoIterator<Item = Range>,
) -> QueryResult<()> {
    let mut lines = text.split('\n');
    let mut line = lines.next().unwrap_or_default();
    let mut line_number = 0;
    let mut end = Position::default();
    for range in ranges {
        if range.start < end || range.start > range.end {
            return Err(invalid("overlapping or reversed ranges"));
        }
        for position in [range.start, range.end] {
            let advance = position.line - line_number;
            if advance > 0 {
                line = lines
                    .nth(advance as usize - 1)
                    .ok_or_else(|| invalid("line outside document"))?;
                line_number = position.line;
            }
            if !line
                .strip_suffix('\r')
                .unwrap_or(line)
                .is_char_boundary(position.character as usize)
            {
                return Err(invalid("column outside line or inside UTF-8 character"));
            }
        }
        end = range.end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_document_limit_covers_metadata_and_growth_during_the_read() {
        let data = vec![b'x'; MAX_SAVED_BYTES + 2];
        let mut source = data.as_slice();
        assert!(read_limited(&mut source, data.len() as u64).is_err());
        assert_eq!(source.len(), data.len());
        assert!(read_limited(&mut source, 32).is_err());
        assert_eq!(source.len(), 1);
        assert_eq!(
            read_limited(&data[..MAX_SAVED_BYTES], MAX_SAVED_BYTES as u64)
                .unwrap()
                .len(),
            MAX_SAVED_BYTES
        );
        assert!(read_limited(&[0xff][..], 1).is_err());
    }
}
