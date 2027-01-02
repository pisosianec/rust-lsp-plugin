//! Enrich a single reference page using the same analyzer view as the lookup.

use super::super::navigation::{document_symbols, location_key};
use super::*;
use lsp_types::Location;

// The request's compact flag selects excerpts. The independent detail setting
// switches between the full list and a map keyed by the displayed path.
#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum References {
    Locations(Vec<DocumentLocation>),
    Files(Vec<FileReferences>),
}

#[derive(Serialize, JsonSchema)]
pub(super) struct FileReferences {
    #[serde(serialize_with = "paths::serialize")]
    document_path: PathBuf,
    references: Vec<Reference>,
}

#[derive(Serialize, JsonSchema)]
struct Reference {
    position: TextPosition,
    #[serde(flatten)]
    context: Context,
}

#[derive(Serialize, JsonSchema)]
struct Context {
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(flatten)]
    source: Source,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum Source {
    Available { source: String },
    Unavailable { source_unavailable: bool },
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum GroupedReferences {
    Ranges(BTreeMap<String, Vec<TextRange>>),
    Excerpts(BTreeMap<String, Vec<CompactReference>>),
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompactReference {
    at: TextPosition,
    #[serde(flatten)]
    context: Context,
}

impl Compact for References {
    type Output = GroupedReferences;

    fn compact(self, view: &View) -> Self::Output {
        match self {
            Self::Locations(locations) => {
                let mut groups = BTreeMap::<_, Vec<_>>::new();
                for location in locations {
                    groups
                        .entry(view.path(&location.document_path))
                        .or_default()
                        .push(location.range);
                }
                GroupedReferences::Ranges(groups)
            }
            Self::Files(files) => {
                let mut groups = BTreeMap::<_, Vec<_>>::new();
                for file in files {
                    let entries = file.references.into_iter().map(|entry| CompactReference {
                        at: entry.position,
                        context: entry.context,
                    });
                    groups
                        .entry(view.path(&file.document_path))
                        .or_default()
                        .extend(entries);
                }
                GroupedReferences::Excerpts(groups)
            }
        }
    }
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
) -> Result<Paged<References>, WorkspaceSessionError> {
    let mut locations: Vec<_> = locations.into_iter().map(normalize_location).collect();
    if !compact {
        let Paged { data, page } = page.locations(locations)?;
        return Ok(Paged {
            data: References::Locations(data),
            page,
        });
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
            let mut truncated = false;
            let symbol = symbol.map(|item| {
                let (name, cut) = excerpt(&item.symbol.name, 0, SYMBOL_BYTES);
                truncated |= cut;
                name.to_owned()
            });
            while lines.next_if(|(i, _)| *i < line as usize).is_some() {}
            let source = if let Some((_, source)) = lines.peek()
                && source.is_char_boundary(character as usize)
            {
                let (source, cut) = excerpt(source, character as usize, SOURCE_BYTES);
                truncated |= cut;
                Source::Available {
                    source: source.trim().to_owned(),
                }
            } else {
                Source::Unavailable {
                    source_unavailable: true,
                }
            };
            references.push(Reference {
                position: location.range.start,
                context: Context {
                    symbol,
                    source,
                    truncated,
                },
            });
        }
        files.push(FileReferences {
            document_path: path.clone(),
            references,
        });
    }
    Ok(Paged::new(References::Files(files), page))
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
    fn grouped_excerpts_keep_context_and_combine_repeated_paths() {
        let file = |line, symbol, source, truncated| FileReferences {
            document_path: "a.rs".into(),
            references: vec![Reference {
                position: TextPosition { line, character: 3 },
                context: Context {
                    symbol,
                    source,
                    truncated,
                },
            }],
        };
        let data = References::Files(vec![
            file(
                1,
                Some("f".into()),
                Source::Available {
                    source: "fn f".into(),
                },
                true,
            ),
            file(
                4,
                None,
                Source::Unavailable {
                    source_unavailable: true,
                },
                false,
            ),
        ]);
        assert_eq!(
            json!(data),
            json!([
                {"document_path":"a.rs","references":[
                    {"position":"1:3","symbol":"f","source":"fn f","truncated":true}
                ]},
                {"document_path":"a.rs","references":[
                    {"position":"4:3","source_unavailable":true}
                ]}
            ])
        );
        assert_eq!(
            json!(data.compact(&View::default())),
            json!({"a.rs":[
                {"at":"1:3","symbol":"f","source":"fn f","truncated":true},
                {"at":"4:3","source_unavailable":true}
            ]})
        );
    }

    #[test]
    fn excerpts_keep_the_target_inside_utf8_boundaries() {
        let text = "å".repeat(300) + "target" + &"文".repeat(300);
        let (source, cut) = excerpt(&text, 600, 33);
        assert!(cut && source.len() <= 33 && source.contains("target"));
        assert_eq!(excerpt("short", 2, 33), ("short", false));
        assert_eq!(excerpt("short", 5, 3), ("ort", true));
    }
}
