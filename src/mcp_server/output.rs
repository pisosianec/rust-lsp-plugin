//! Handlers return full Rust values. Select a wire representation only after
//! paging, once the registry has resolved the canonical workspace root.

use super::*;
use paths::View;
use schemars::{JsonSchema, generate::SchemaSettings};
use serde::Serialize;
use serde_json::{Map, Value};

pub(super) trait Compact: Serialize + JsonSchema + Sized {
    type Output: Serialize + JsonSchema;

    fn compact(self, view: &View) -> Self::Output;

    fn schema() -> Arc<Object> {
        plain_schema::<Views<Executed<Self>, CompactExecuted<Self::Output>>>()
    }
}

macro_rules! same_view {
    ($($ty:ty),+ $(,)?) => {$(
        impl Compact for $ty {
            type Output = Self;
            fn compact(self, _: &View) -> Self { self }
        }
    )+};
}

pub(super) use same_view;

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum Views<Full, Short> {
    Full(Full),
    Compact(Short),
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Executed<T> {
    #[serde(flatten)]
    pub result: T,
    pub execution: ToolExecutionSummary,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompactExecuted<T> {
    #[serde(flatten)]
    result: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<ToolExecutionSummary>,
}

impl<T: Compact> Compact for Executed<T> {
    type Output = CompactExecuted<T::Output>;

    fn compact(self, view: &View) -> Self::Output {
        CompactExecuted {
            result: self.result.compact(view),
            execution: (self.execution != ToolExecutionSummary::default())
                .then_some(self.execution),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Data<T> {
    pub data: T,
}

impl<T: Serialize + JsonSchema> Compact for Data<T> {
    type Output = Self;

    fn schema() -> Arc<Object> {
        plain_schema::<CompactExecuted<Self>>()
    }

    fn compact(self, _: &View) -> Self {
        self
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct RenamePreview {
    pub data: RenameSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_edit: Option<WorkspaceEditSummary>,
}

same_view!(RenamePreview);

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Source {
    Saved,
    Buffer,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct SnapshotInfo {
    source: Source,
    version: Option<i32>,
}

impl From<&snapshot::Snapshot<'_>> for SnapshotInfo {
    fn from(doc: &snapshot::Snapshot<'_>) -> Self {
        Self {
            source: if doc.version.is_some() {
                Source::Buffer
            } else {
                Source::Saved
            },
            version: doc.version,
        }
    }
}

impl SnapshotInfo {
    pub(super) fn compact(self) -> Option<Self> {
        self.version.is_some().then_some(self)
    }
}

impl Compact for Vec<DocumentLocation> {
    type Output = Vec<String>;

    fn compact(self, view: &View) -> Self::Output {
        self.iter().map(|location| view.loc(location)).collect()
    }
}

#[derive(Serialize, JsonSchema, PartialEq)]
pub(super) struct CompactSymbol {
    pub name: String,
    pub kind: String,
    pub loc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

pub(super) fn compact_kind(kind: String) -> String {
    match kind.as_str() {
        "function" => "fn".into(),
        "module" => "mod".into(),
        "constant" => "const".into(),
        "variable" => "var".into(),
        _ => kind,
    }
}

impl Compact for SymbolSummary {
    type Output = CompactSymbol;

    fn compact(self, view: &View) -> CompactSymbol {
        CompactSymbol {
            name: self.name,
            kind: compact_kind(self.kind),
            loc: view.loc(&self.location),
            parent: self.container_name,
        }
    }
}

impl Compact for Vec<SymbolSummary> {
    type Output = Vec<CompactSymbol>;

    fn compact(self, view: &View) -> Self::Output {
        self.into_iter()
            .map(|symbol| symbol.compact(view))
            .collect()
    }
}

type Object = Map<String, Value>;

pub(super) fn plain_schema<T: JsonSchema>() -> Arc<Object> {
    // The input contract accepts legacy position objects. Output coordinates
    // are always strings, and optional cursors can be explicitly null.
    let schema = SchemaSettings::draft07()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<T>();
    let Value::Object(mut schema) = schema.to_value() else {
        unreachable!("MCP outputs have object schemas")
    };
    schema::compact_output(&mut schema);
    schema.remove("$schema");
    schema.insert("type".into(), Value::String("object".into()));
    Arc::new(schema)
}

pub(super) fn output_schema<T: Compact>() -> Arc<Object> {
    T::schema()
}

pub(super) fn response_views<T: Compact>(result: T) -> Result<CallToolResult, ErrorData> {
    paths::with_view(|view| {
        let wire = match view.detail() {
            input::Detail::Full => Views::Full(result),
            input::Detail::Compact => Views::Compact(result.compact(view)),
        };
        let value = serde_json::to_value(wire)
            .map_err(|_| ServerError::protocol("invalid tool response"))?;
        let text = value.to_string();
        if text.len() > view.budget() {
            return Err(ServerError::invalid_input(
                "response exceeds budget, reduce the page or batch size",
            )
            .into());
        }
        Ok(CallToolResult {
            content: vec![rmcp::model::Content::text(text)],
            structured_content: Some(value),
            is_error: Some(false),
            meta: None,
        })
    })
}

pub(super) fn completed<T: Compact>(result: T) -> Result<CallToolResult, ErrorData> {
    response_views(Executed {
        result,
        execution: ToolExecutionSummary::default(),
    })
}
