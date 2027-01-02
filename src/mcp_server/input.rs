//! MCP inputs compose a workspace, one selector and tool-specific options.
//! Flatten only at the wire boundary to preserve existing client requests.

use super::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub(super) enum Detail {
    #[default]
    Compact,
    Full,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Options {
    #[serde(default)]
    pub detail: Detail,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Request<T> {
    workspace_root: PathBuf,
    #[serde(flatten)]
    options: Options,
    #[serde(flatten)]
    args: T,
}

impl<T> Request<T> {
    pub(super) fn split(self) -> Result<(PathBuf, T), ServerError> {
        if !self.workspace_root.is_absolute() {
            return Err(ServerError::invalid_input(
                "workspace root must be an absolute path",
            ));
        }
        paths::begin(Some(&self.workspace_root), self.options.detail);
        Ok((self.workspace_root, self.args))
    }
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Empty {}

#[derive(Deserialize, JsonSchema)]
pub(super) struct PagedInput<T> {
    #[serde(flatten)]
    pub target: T,
    #[serde(flatten)]
    pub page: query::Page,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("not" = {"required":["loc","document_path"]}))]
pub(super) struct OptionalFile {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "PathBuf")]
    document_path: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    loc: Option<String>,
}

// Absence enables the alternative selector. Explicit null is not a selector.
pub(super) fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl OptionalFile {
    fn parts(self, root: &Path) -> Result<Option<(PathBuf, Option<TextRange>)>, ServerError> {
        let (path, selection) = match (self.document_path, self.loc) {
            (None, None) => return Ok(None),
            (Some(path), None) => (path, None),
            (Some(_), Some(_)) => {
                return Err(ServerError::invalid_input(
                    "use loc or document_path, not both",
                ));
            }
            // Split at the last separator so file names containing '>' round-trip.
            (None, Some(loc)) => match loc.rsplit_once('>') {
                None => (PathBuf::from(loc), None),
                Some((path, suffix)) => {
                    let range = if suffix.contains('-') {
                        TextRange::parse(suffix).map_err(ServerError::invalid_input)?
                    } else {
                        let point =
                            TextPosition::parse(suffix).map_err(ServerError::invalid_input)?;
                        TextRange {
                            start: point,
                            end: point,
                        }
                    };
                    (PathBuf::from(path), Some(range))
                }
            },
        };
        let path = paths::resolve(root, path)?;
        paths::record_document(&path);
        Ok(Some((path, selection)))
    }

    pub(super) fn optional(self, root: &Path) -> Result<Option<PathBuf>, ServerError> {
        match self.parts(root)? {
            None => Ok(None),
            Some((path, None)) => Ok(Some(path)),
            Some((_, Some(_))) => Err(ServerError::invalid_input("expected a file path only")),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("anyOf" = [{"required":["document_path"]},{"required":["loc"]}]))]
pub(super) struct File {
    #[serde(flatten)]
    selector: OptionalFile,
}

impl File {
    pub(super) fn resolve(self, root: &Path) -> Result<PathBuf, ServerError> {
        self.selector.optional(root)?.ok_or_else(missing_file)
    }
}

fn missing_file() -> ServerError {
    ServerError::invalid_input("supply document_path or loc")
}

fn selection<T>(suffix: Option<T>, separate: Option<T>) -> Result<Option<T>, ServerError> {
    match (suffix, separate) {
        (Some(_), Some(_)) => Err(ServerError::invalid_input(
            "supply a path and one selection",
        )),
        (a, b) => Ok(a.or(b)),
    }
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct OptionalPoint {
    #[serde(flatten)]
    file: File,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "TextPosition")]
    position: Option<TextPosition>,
}

impl OptionalPoint {
    pub(super) fn optional(
        self,
        root: &Path,
    ) -> Result<(PathBuf, Option<TextPosition>), ServerError> {
        let (path, suffix) = self.file.selector.parts(root)?.ok_or_else(missing_file)?;
        Ok((
            path,
            selection(suffix.map(|range| range.start), self.position)?,
        ))
    }
}

// loc can replace a separate selection only when it includes coordinates.
pub(super) fn located() -> Value {
    json!({"required":["loc"], "properties":{"loc":{"pattern":"^.+>[0-9]+:[0-9]+(-[0-9]+:[0-9]+)?$"}}})
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("oneOf" = [
    {"required":["position"]},
    located()
]))]
pub(super) struct Point {
    #[serde(flatten)]
    selector: OptionalPoint,
}

impl Point {
    pub(super) fn resolve(self, root: &Path) -> Result<(PathBuf, TextPosition), ServerError> {
        let (path, position) = self.selector.optional(root)?;
        Ok((
            path,
            position.ok_or_else(|| ServerError::invalid_input("expected a position"))?,
        ))
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(extend("oneOf" = [
    {"required":["range"]},
    located()
]))]
pub(super) struct AtRange {
    #[serde(flatten)]
    file: File,
    /// Use equal endpoints at the cursor.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "TextRange")]
    range: Option<TextRange>,
}

impl AtRange {
    pub(super) fn resolve(self, root: &Path) -> Result<(PathBuf, TextRange), ServerError> {
        let (path, suffix) = self.file.selector.parts(root)?.ok_or_else(missing_file)?;
        let range = selection(suffix, self.range)?
            .ok_or_else(|| ServerError::invalid_input("expected a range"))?;
        Ok((path, range))
    }
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Contents {
    #[serde(flatten)]
    pub file: File,
    pub text: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Open {
    #[serde(flatten)]
    pub contents: Contents,
    /// Defaults to Rust.
    pub language_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Change {
    #[serde(flatten)]
    pub contents: Contents,
    pub version: i32,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct Rename {
    #[serde(flatten)]
    pub target: Point,
    pub new_name: String,
}

// Serde's flattened structs cannot reliably deny unknown fields. Check the
// same names we publish to clients before invoking any analyzer operation.
pub(super) fn validate_fields(
    tool: &rmcp::model::Tool,
    args: &Map<String, Value>,
) -> Result<(), ServerError> {
    let schema = &tool.input_schema;
    let fields = &schema["properties"];
    for (name, value) in args {
        let Some(field) = fields.get(name) else {
            return Err(ServerError::invalid_input("unexpected tool argument"));
        };
        let Some(items) = value.as_array() else {
            continue;
        };
        if let Some(max) = field["maxItems"].as_u64()
            && items.len() as u64 > max
        {
            return Err(ServerError::invalid_input(format!(
                "expected at most {max} entries in {name}"
            )));
        }
        if let Some(def) = field["items"]["$ref"]
            .as_str()
            .and_then(|s| s.strip_prefix("#/definitions/"))
            && let Some(properties) = schema["definitions"][def]["properties"].as_object()
            && items
                .iter()
                .filter_map(Value::as_object)
                .any(|item| item.keys().any(|key| !properties.contains_key(key)))
        {
            return Err(ServerError::invalid_input(
                "unexpected batch argument, set detail on the whole batch",
            ));
        }
    }
    Ok(())
}

pub(super) fn describe(tool: &mut rmcp::model::Tool) {
    let schema = Arc::make_mut(&mut tool.input_schema);
    for key in ["$schema", "title", "description"] {
        schema.remove(key);
    }
    schema.insert("additionalProperties".into(), false.into());
    if let Some(defs) = schema
        .get_mut("definitions")
        .and_then(serde_json::Value::as_object_mut)
    {
        for def in defs
            .values_mut()
            .filter_map(serde_json::Value::as_object_mut)
        {
            schema::compact_output(def);
        }
    }
}
