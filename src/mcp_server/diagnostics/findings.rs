//! Single-file reports keep the originating path on related diagnostics.
//! A batch moves it to the file group after selecting the diagnostic page.

use super::*;

type Single = Executed<Paged<Report>>;
type Grouped = batch::Batch<Finding>;
pub(super) type DiagnosticsOutput =
    Views<Views<Single, <Single as Compact>::Output>, Views<Grouped, <Grouped as Compact>::Output>>;

#[derive(Serialize, JsonSchema)]
pub(super) struct Report {
    #[serde(flatten)]
    pub snapshot: SnapshotInfo,
    pub errors: usize,
    pub reliable: bool,
    pub incomplete_reason: Option<&'static str>,
    pub items: Vec<Diagnostic>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompactReport {
    #[serde(flatten)]
    snapshot: Option<SnapshotInfo>,
    errors: usize,
    reliable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    incomplete_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    items: Vec<CompactDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<PageMetadata>,
}

impl Compact for Paged<Report> {
    type Output = CompactReport;

    fn compact(self, view: &View) -> Self::Output {
        let report = self.data;
        CompactReport {
            snapshot: report.snapshot.compact(),
            errors: report.errors,
            reliable: report.reliable,
            incomplete_reason: report.incomplete_reason,
            items: report
                .items
                .into_iter()
                .map(|item| CompactDiagnostic {
                    document_path: (!view.is_document(&item.document_path))
                        .then(|| view.path(&item.document_path)),
                    finding: item.finding.compact(view),
                })
                .collect(),
            page: self.page.filter(|page| page.truncated),
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Diagnostic {
    #[serde(serialize_with = "paths::serialize")]
    pub document_path: PathBuf,
    #[serde(flatten)]
    pub finding: Finding,
}

#[derive(Serialize, JsonSchema)]
struct CompactDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    document_path: Option<String>,
    #[serde(flatten)]
    finding: CompactFinding,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Message {
    #[schemars(with = "String")]
    pub range: TextRange,
    pub message: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Related {
    pub location: DocumentLocation,
    pub message: String,
}

#[derive(Serialize, JsonSchema)]
struct CompactRelated {
    loc: String,
    message: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Finding {
    #[serde(flatten)]
    pub message: Message,
    pub severity: Option<Severity>,
    pub code: Option<String>,
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_information: Option<Vec<Related>>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompactFinding {
    #[serde(flatten)]
    message: Message,
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<Severity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    related_information: Option<Vec<CompactRelated>>,
}

impl Compact for Finding {
    type Output = CompactFinding;

    fn compact(self, view: &View) -> Self::Output {
        CompactFinding {
            message: self.message,
            severity: self.severity,
            code: self.code,
            source: self.source,
            related_information: self.related_information.map(|entries| {
                entries
                    .into_iter()
                    .map(|info| CompactRelated {
                        loc: view.loc(&info.location),
                        message: info.message,
                    })
                    .collect()
            }),
        }
    }
}
