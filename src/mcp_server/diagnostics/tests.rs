use super::*;

fn report(value: Value) -> QueryResult<Diagnostics> {
    collect(
        serde_json::from_value(value).unwrap(),
        Path::new("main.rs"),
        None,
        None,
        true,
    )
}

#[test]
fn empty_and_incomplete_reports_are_distinct() {
    let empty = report(json!({"kind":"full","items":[]})).unwrap();
    assert_eq!(empty.errors, 0);
    assert!(empty.items.is_empty());
    let unchanged = json!({"kind":"unchanged","resultId":"rust-analyzer"});
    assert!(report(unchanged.clone()).is_err());
    assert!(
        report(json!({"kind":"full","items":[],"relatedDocuments":{
            "file:///dep.rs":unchanged
        }}))
        .is_err()
    );
    assert!(
        serde_json::from_value::<DocumentDiagnosticReport>(json!({"relatedDocuments":{}})).is_err()
    );
    for status in [
        "No workspaces",
        "Analysis:\nDoes not belong to any crate",
        "Analysis:\n    Origin: Library\nVersion: \n    Origin: Local {}",
    ] {
        assert!(!local_crate(status));
    }
    assert!(local_crate(
        "Analysis:\nCrates for file 1:\nCrate: main\n    Origin: Local {}\nVersion: "
    ));
}

#[test]
fn disabled_diagnostics_and_changed_analysis_make_empty_reports_unreliable() {
    let prefix = "Analysis:\n    Origin: Local {}\nVersion: \nConfiguration: \nConfig {";
    for setting in [
        "diagnostics_enable: false,",
        "diagnostics_enable \t:  \n false,",
        "diagnostics_enable:true, source_root: {diagnostics_enable:false}",
    ] {
        let status = format!("{prefix} {setting} }}");
        assert!(incomplete_reason(&status, Some(2), Some(2)).is_some());
    }
    let status =
        format!("{prefix} diagnostics_enable: true, diagnostics_enableExperimental: false }}");
    assert!(incomplete_reason(&status, Some(2), Some(2)).is_none());
    assert!(incomplete_reason(&status, Some(2), Some(3)).is_some());
    assert!(incomplete_reason(&status, None, None).is_some());
    assert!(incomplete_reason(&status, Some(1), None).is_some());
    assert!(incomplete_reason("Analysis:\n    Origin: Local {}", Some(2), Some(2)).is_some());
}

#[test]
fn filtering_keeps_error_count_and_preserves_related_locations() {
    let report = json!({
        "kind":"full", "items":[
            {"message":"bad name","severity":1,"code":"E0001","range":Range::default()},
            {"message":"unused","severity":2,"code":7,"range":Range::default(),
             "relatedInformation":[{"location":{"uri":"file:///other.rs","range":Range::default()},"message":"see here"}]}
        ],
        "relatedDocuments":{"file:///other.rs":{"kind":"full","items":[
            {"message":"other","severity":1,"code":"E0001","range":Range::default()}
        ]}}
    });
    let pull = |severity, code, related| {
        collect(
            serde_json::from_value(report.clone()).unwrap(),
            Path::new("main.rs"),
            severity,
            code,
            related,
        )
        .unwrap()
    };
    let warnings = pull(Some(Severity::Warning), Some("7"), true);
    assert_eq!(warnings.errors, 2);
    assert_eq!(warnings.items.len(), 1);
    let item = json!(warnings.items[0]);
    let detail = &item["related_information"][0];
    assert_eq!(item["range"], "0:0-0:0");
    assert_eq!(detail["location"]["range"], "0:0-0:0");
    assert_eq!(detail["location"]["document_path"], "/other.rs");
    assert_eq!(detail["message"], "see here");
    assert_eq!(pull(None, Some("E0001"), true).items.len(), 2);
    assert_eq!(pull(None, Some("E0001"), false).items.len(), 1);
    assert!(pull(Some(Severity::Hint), None, true).items.is_empty());
    assert!(
        json!(pull(None, None, false).items[1])
            .get("related_information")
            .is_none()
    );
}

#[test]
fn compact_reports_preserve_related_paths_and_incomplete_reasons() {
    let doc = Snapshot {
        text: "".into(),
        version: None,
        path: PathBuf::from("main.rs"),
        id: lsp_types::TextDocumentIdentifier::new("file:///main.rs".parse().unwrap()),
    };
    let diagnostics = report(json!({
        "kind":"full", "items":[{
            "message":"check","range":Range::default(),
            "relatedInformation":[{"message":"related","location":{
                "uri":"file:///other.rs","range":Range::default()
            }}]
        }],
        "relatedDocuments":{"file:///other.rs":{"kind":"full","items":[
            {"message":"another","range":Range::default()}
        ]}}
    }))
    .unwrap();
    let (items, page) = Page::default().items(diagnostics.items).unwrap();
    let full = Paged::new(
        Report {
            snapshot: SnapshotInfo::from(&doc),
            errors: diagnostics.errors,
            reliable: false,
            incomplete_reason: Some("disabled"),
            items,
        },
        page,
    );
    let encoded = json!(full);
    assert_eq!(encoded["data"]["source"], "saved");
    assert!(encoded["data"]["version"].is_null());
    assert_eq!(encoded["data"]["items"][0]["document_path"], "main.rs");
    let full = Executed {
        result: full,
        execution: ToolExecutionSummary {
            cancellation: Some(CancellationSummary {
                requested: true,
                reason: None,
            }),
            ..Default::default()
        },
    };
    let compact = full.compact(&View::for_document(doc.path));
    assert_eq!(
        json!(compact),
        json!({
            "execution":{"progress_phase":"completed","cancellation":{"requested":true}},
            "errors":0, "reliable":false, "incomplete_reason":"disabled",
            "items":[
                {"message":"check","range":"0:0-0:0","related_information":[
                    {"loc":"/other.rs>0:0-0:0","message":"related"}
                ]},
                {"document_path":"/other.rs","message":"another","range":"0:0-0:0"}
            ]
        })
    );
}

#[test]
fn nested_selectors_keep_the_flat_wire_contract() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let request = json!({
        "workspace_root":root, "detail":"full", "loc":"main.rs>2:4",
        "action_id":"preview", "expected_version":2, "limit":1
    });
    assert!(serde_json::from_value::<input::Request<ResolveInput>>(request.clone()).is_ok());
    let resolve = serde_json::from_value::<ResolveInput>(request).unwrap();
    assert_eq!(resolve.request.target.expected_version, Some(2));
    assert_eq!(resolve.request.page.limit, Some(1));
    let (path, range) = resolve.request.target.selection.resolve(root).unwrap();
    assert_eq!(path, root.join("main.rs"));
    assert_eq!(String::from(range), "2:4-2:4");
    let ssr: SsrInput = serde_json::from_value(json!({
        "loc":"main.rs>2:4-3:5", "query":"x ==>> y", "parse_only":true
    }))
    .unwrap();
    let (_, position) = ssr.target.selection.resolve(root).unwrap();
    assert_eq!(String::from(position), "2:4");
    let input: DiagnosticsInput = serde_json::from_value(json!({"loc":"main.rs>1:0"})).unwrap();
    assert!(input.target.selection.optional(root).is_err());
}

#[test]
fn typed_parameters_and_utf8_selections_reject_malformed_input() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let base = json!({"document_path":"main.rs"});
    let mut input = base.clone();
    input["severity"] = json!("critical");
    assert!(serde_json::from_value::<DiagnosticsInput>(input).is_err());
    let missing = serde_json::from_value::<ActionsInput>(base.clone()).unwrap();
    assert!(missing.target.selection.resolve(root).is_err());
    let mut input = base;
    input["range"] = json!({"start":"1:0","end":"1:9"});
    assert!(serde_json::from_value::<ResolveInput>(input.clone()).is_err());
    input["action_id"] = json!("action");
    input["expected_version"] = json!(0);
    input["offset"] = json!(7);
    let resolve: ResolveInput = serde_json::from_value(input).unwrap();
    assert_eq!(resolve.request.target.expected_version, Some(0));
    assert_eq!(resolve.request.page.offset, 7);
    let (_, range) = resolve.request.target.selection.resolve(root).unwrap();
    assert_eq!(String::from(range), "1:0-1:9");
    for (start, end) in [(0, 0), (4, 0), (0, 2), (1, 4), (0, 5)] {
        let range = Range::new(Position::new(0, start), Position::new(0, end));
        assert!(actions::validate_selections("🦀", &mut [range]).is_err());
    }
    assert!(actions::validate_selections("🦀", &mut []).is_ok());
    let range = Range::new(Position::new(0, 0), Position::new(0, 4));
    assert!(actions::validate_selections("🦀", &mut [range, range]).is_err());
    assert!(check_ssr_limits(" ", 0).is_err());
    assert!(check_ssr_limits("q", MAX_SSR_SELECTIONS + 1).is_err());
    assert!(check_ssr_limits(&"x".repeat(MAX_SSR_QUERY_BYTES + 1), 0).is_err());
    assert!(check_ssr_limits(&"x".repeat(MAX_SSR_QUERY_BYTES), MAX_SSR_SELECTIONS).is_ok());
}

#[test]
fn ordered_validation_visits_large_utf8_documents_and_the_final_empty_line() {
    let text = "abc🦀\r\n".repeat(8192);
    let ranges = (0..8192).map(|line| Range::new(Position::new(line, 3), Position::new(line, 7)));
    assert!(snapshot::validate_ranges(&text, ranges).is_ok());
    let last = |line, column| Range::new(Position::default(), Position::new(line, column));
    assert!(snapshot::validate_ranges(&text, [last(8192, 0)]).is_ok());
    for invalid in [
        last(8192, 1),
        last(8191, 8),
        last(8191, 4),
        last(u32::MAX, 0),
    ] {
        assert!(snapshot::validate_ranges(&text, [invalid]).is_err());
    }
}

#[test]
fn secondary_saved_file_changes_are_rejected_even_when_current_text_matches() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let revision = snapshot::fingerprint(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/Cargo.toml"
    )));
    let check = |at| snapshot::check_secondary(&path, revision, at);
    assert!(check(modified - Duration::from_secs(1)).is_err());
    assert!(check(modified).is_err());
    let later = modified + Duration::from_secs(1);
    assert!(check(later).is_ok());
    assert!(snapshot::check_secondary(&path, revision ^ 1, later).is_err());
}
