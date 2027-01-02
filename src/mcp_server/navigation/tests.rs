use super::*;
use serde_json::json;

fn range(line: u32, start: u32, end: u32) -> Range {
    Range::new(Position::new(line, start), Position::new(line, end))
}

#[test]
fn inputs_default_to_standard_search_and_both_call_directions() {
    let mut input = json!({
        "document_path": "lib.rs",
        "position": "2:11", "offset": 3, "limit": 4,
    });
    let impls: ImplementationsInput = serde_json::from_value(input.clone()).unwrap();
    assert!(matches!(impls.mode, implementations::Mode::Fast));
    assert_eq!(impls.page.offset, 3);
    assert_eq!(impls.page.limit, Some(4));
    let calls: CallsInput = serde_json::from_value(input.clone()).unwrap();
    assert!(calls.direction == Direction::Both);
    let root = std::env::current_dir().unwrap();
    let (path, position) = calls.target.resolve(&root).unwrap();
    assert_eq!(path, root.join("lib.rs"));
    assert_eq!(position.character, 11);
    input["mode"] = json!("heuristic");
    input["direction"] = json!("other");
    assert!(serde_json::from_value::<ImplementationsInput>(input.clone()).is_err());
    assert!(serde_json::from_value::<CallsInput>(input).is_err());
}

#[test]
fn direction_schema_lists_aliases_and_full_responses_use_long_names() {
    let schema = json!(schemars::schema_for!(Direction));
    assert_eq!(
        schema["enum"],
        json!(["in", "out", "both", "incoming", "outgoing"])
    );
    for (short, long) in [("in", "incoming"), ("out", "outgoing"), ("both", "both")] {
        for spelling in [short, long] {
            let direction: Direction = serde_json::from_value(json!(spelling)).unwrap();
            assert_eq!(json!(direction), long);
        }
    }
}

#[test]
fn nested_symbols_preserve_the_name_selection_and_enclosing_span() {
    let response = serde_json::from_value(json!([{
        "name":"outer", "kind":2, "range": range(0, 0, 34),
        "selectionRange":range(0, 4, 9),
        "children": [{
            "name":"inner", "kind":12, "range":range(0, 12, 25),
            "selectionRange":range(0, 15, 20), "detail":"fn inner()"
        }]
    }]))
    .unwrap();
    let symbols = outline(Path::new("lib.rs"), Some(response));
    assert_eq!(symbols.len(), 2);
    assert_eq!(symbols[0].depth, Some(0));
    assert_eq!(symbols[1].depth, Some(1));
    assert_eq!(symbols[1].symbol.container_name.as_deref(), Some("outer"));
    assert_eq!(symbols[1].symbol.kind, "function");
    assert_eq!(symbols[1].symbol.location.range.start.character, 15);
    assert_eq!(symbols[1].range.start.character, 12);
    assert_eq!(symbols[1].detail.as_deref(), Some("fn inner()"));
}

#[test]
fn flat_symbols_keep_the_analyzer_location_and_container() {
    let response = serde_json::from_value(json!([{
        "name":"foo", "kind":12, "containerName":"mod_a",
        "location":{"uri":"file:///other.rs", "range":range(2, 3, 6)}
    }]))
    .unwrap();
    let symbols = outline(Path::new("lib.rs"), Some(response));
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0].depth, None);
    assert_eq!(symbols[0].symbol.container_name.as_deref(), Some("mod_a"));
    assert!(
        symbols[0]
            .symbol
            .location
            .document_path
            .ends_with("other.rs")
    );
    assert_eq!(symbols[0].range, symbols[0].symbol.location.range);
}

#[test]
fn call_sites_are_ordered_deduplicated_and_all_reachable_through_pages() {
    let item = |name: &str| {
        serde_json::from_value(json!({
            "name":name, "kind":12, "uri":format!("file:///{name}.rs"),
            "range":range(2, 0, 15), "selectionRange":range(2, 3, 9), "data":{"id":5}
        }))
        .unwrap()
    };
    let mut calls = Vec::new();
    let mut sites: Vec<_> = (0..=SITES_PER_ROW as u32)
        .rev()
        .map(|n| range(n, 4, 7))
        .collect();
    sites.push(range(0, 4, 7));
    append_calls(
        &mut calls,
        EdgeDirection::Incoming,
        &item("caller"),
        &item("callee"),
        sites,
    );
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].from.name, "caller");
    assert_eq!(calls[0].to.location.range.start.character, 3);
    assert_eq!(calls[0].from_ranges.len(), SITES_PER_ROW);
    let (last, _) = Page {
        offset: 1,
        limit: Some(1),
    }
    .items(calls)
    .unwrap();
    assert_eq!(
        last[0].from_ranges,
        vec![normalize_range(range(SITES_PER_ROW as u32, 4, 7))]
    );
}

#[test]
fn outline_keeps_missing_parents_and_external_locations() {
    let entry = |name: &str, kind: &str, depth, parent: Option<&str>, path: &str| {
        let range = normalize_range(range(1, 4, 9));
        OutlineSymbol {
            symbol: SymbolSummary {
                name: name.into(),
                kind: kind.into(),
                location: DocumentLocation {
                    document_path: path.into(),
                    range: range.clone(),
                },
                container_name: parent.map(str::to_owned),
            },
            range,
            detail: None,
            depth,
        }
    };
    let rows = vec![
        entry("api", "module", Some(1), Some("outer"), "lib.rs"),
        entry("value", "constant", Some(2), Some("api"), "lib.rs"),
        entry("other", "method", None, None, "../other.rs"),
    ];
    let result = rows.compact(&View::for_document("lib.rs".into()));
    assert_eq!(
        json!(result),
        json!([
            {"name":"api","kind":"mod","depth":1,"parent":"outer","at":"1:4"},
            {"name":"value","kind":"const","depth":2,"at":"1:4"},
            {"name":"other","kind":"method","loc":"../other.rs>1:4-1:9"}
        ])
    );
}

#[test]
fn calls_keep_distinct_roots_site_chunks_and_page_boundaries() {
    let node = |path: &str| SymbolSummary {
        name: "run".into(),
        kind: "function".into(),
        container_name: None,
        location: DocumentLocation {
            document_path: path.into(),
            range: normalize_range(range(1, 3, 6)),
        },
    };
    let call = |direction, from, to, line| Call {
        direction,
        from: node(from),
        to: node(to),
        from_ranges: vec![normalize_range(range(line, 4, 7))],
    };
    let (edges, page) = Page {
        offset: 0,
        limit: Some(4),
    }
    .items(vec![
        call(EdgeDirection::Incoming, "b.rs", "a.rs", 2),
        call(EdgeDirection::Incoming, "b.rs", "a.rs", 3),
        call(EdgeDirection::Incoming, "a.rs", "c.rs", 4),
        call(EdgeDirection::Outgoing, "a.rs", "c.rs", 5),
        call(EdgeDirection::Outgoing, "a.rs", "c.rs", 6),
    ])
    .unwrap();
    let calls = Calls {
        edges: Paged::new(edges, page),
        direction: Direction::Both,
        roots_truncated: true,
        prepared: MAX_CALL_ROOTS + 1,
    };
    let full = json!(calls);
    assert_eq!(full["data"][0]["direction"], "incoming");
    assert_eq!(full["data"][3]["from_ranges"][0], "5:4-5:7");
    let result = json!(calls.compact(&View::default()));
    let groups = result["data"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["root"]["loc"], "a.rs>1:3-1:6");
    assert_eq!(groups[0]["in"][1]["sites"][0], "3:4-3:7");
    assert_eq!(groups[0]["out"][0]["sites"][0], "5:4-5:7");
    assert_eq!(groups[1]["root"]["loc"], "c.rs>1:3-1:6");
    assert!(groups[1].get("out").is_none());
    assert_eq!(result["page"], full["page"]);
    assert_eq!(result["page"]["next_offset"], 4);
    assert_eq!(result["roots_truncated"], true);
    assert_eq!(result["prepared"], MAX_CALL_ROOTS + 1);
}
