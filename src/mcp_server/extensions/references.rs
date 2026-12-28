//! Enrich a single reference page using the same analyzer view as the lookup.

use super::super::navigation::{document_symbols, location_key};
use super::*;
use lsp_types::Location;

#[derive(JsonSchema, serde::Serialize)]
#[serde(untagged)]
pub(super) enum Reference {
    Location(DocumentLocation),
    File {
        document_path: PathBuf,
        references: Vec<Value>,
    },
}

// Each distinct file needs two more requests. Bound the work even when every
// reference points at a different file and return a continuation as usual.
const MAX_FILES: usize = 16;
const MAX_REFERENCES: usize = 100;
const SOURCE_BYTES: usize = 192;
const SYMBOL_BYTES: usize = 80;

pub(super) fn render(
    session: &WorkspaceSession,
    locations: Vec<Location>,
    mut page: Page,
    compact: bool,
) -> Result<Value, WorkspaceSessionError> {
    let mut locations: Vec<_> = locations.into_iter().map(normalize_location).collect();
    if !compact {
        return page.locations(locations, Reference::Location);
    }
    locations.sort_unstable_by(|a, b| location_key(a).cmp(&location_key(b)));
    let same_file = |a: &DocumentLocation, b: &DocumentLocation| a.document_path == b.document_path;
    let remaining = locations.get(page.offset..).unwrap_or_default();
    if !remaining.is_empty() {
        let length = remaining[..remaining.len().min(MAX_REFERENCES)]
            .chunk_by(same_file)
            .take(MAX_FILES)
            .map(<[DocumentLocation]>::len)
            .sum();
        page.limit = Some(page.limit.unwrap_or(MAX_REFERENCES).min(length));
    }
    let (locations, page) = page.items(locations)?;
    let mut files = Vec::new();
    for group in locations.chunk_by(same_file) {
        let path = &group[0].document_path;
        if !path.is_absolute() {
            return Err(unsupported("reference context requires file locations"));
        }
        let symbols = document_symbols(session, path)?;
        extension(session, "viewFileText")?;
        let text: String = session.typed_request(
            "rust-analyzer/viewFileText",
            session.text_document_identifier(path)?,
        )?;
        let mut lines = text.lines().enumerate().peekable();
        let mut references = Vec::new();
        for location in group {
            let position @ Position { line, character } = to_lsp_position(location.range.start);
            let symbol = symbols.iter().rev().find(|item| {
                to_lsp_position(item.range.start) <= position
                    && position < to_lsp_position(item.range.end)
            });
            let mut entry = json!({"position":format!("{line}:{character}")});
            let mut truncated = false;
            if let Some(item) = symbol {
                let (name, cut) = excerpt(&item.name, 0, SYMBOL_BYTES);
                entry["symbol"] = json!(name);
                truncated |= cut;
            }
            while lines.next_if(|(i, _)| *i < line as usize).is_some() {}
            if let Some((_, source)) = lines.peek()
                && source.is_char_boundary(character as usize)
            {
                let (source, cut) = excerpt(source, character as usize, SOURCE_BYTES);
                entry["source"] = json!(source.trim());
                truncated |= cut;
            } else {
                entry["source_unavailable"] = json!(true);
            }
            if truncated {
                entry["truncated"] = json!(true);
            }
            references.push(entry);
        }
        files.push(Reference::File {
            document_path: path.clone(),
            references,
        });
    }
    Ok(json!({"data":files, "page":page}))
}

fn excerpt(line: &str, at: usize, bytes: usize) -> (&str, bool) {
    let start = at
        .saturating_sub(bytes / 2)
        .min(line.len().saturating_sub(bytes));
    let start = line.ceil_char_boundary(start);
    let end = line.floor_char_boundary((start + bytes).min(line.len()));
    (&line[start..end], line.len() > bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_keep_the_target_inside_utf8_boundaries() {
        let text = "å".repeat(300) + "target" + &"文".repeat(300);
        let (source, cut) = excerpt(&text, 600, 33);
        assert!(cut && source.len() <= 33 && source.contains("target"));
        assert_eq!(excerpt("short", 2, 33), ("short", false));
        assert_eq!(excerpt("short", 5, 3), ("ort", true));
    }
}
