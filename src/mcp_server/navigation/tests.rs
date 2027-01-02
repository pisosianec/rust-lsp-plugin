use super::*;

fn range(line: u32, start: u32, end: u32) -> Range {
    Range::new(Position::new(line, start), Position::new(line, end))
}

#[test]
fn inputs_default_to_standard_search_and_both_call_directions() {
    let mut input = json!({
        "workspace_root": "/tmp/example",
        "document_path": "/tmp/example/lib.rs",
        "position": "2:11", "offset": 3, "limit": 4,
    });
    let impls: ImplementationsInput = serde_json::from_value(input.clone()).unwrap();
    assert!(matches!(impls.mode, implementations::Mode::Fast));
    assert_eq!(impls.page.offset, 3);
    assert_eq!(impls.page.limit, Some(4));
    let calls: CallsInput = serde_json::from_value(input.clone()).unwrap();
    assert!(calls.direction == Direction::Both);
    assert_eq!(calls.target.position.character, 11);
    input["mode"] = json!("heuristic");
    input["direction"] = json!("other");
    assert!(serde_json::from_value::<ImplementationsInput>(input.clone()).is_err());
    assert!(serde_json::from_value::<CallsInput>(input).is_err());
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
    assert_eq!(symbols[1].container_name.as_deref(), Some("outer"));
    assert_eq!(symbols[1].kind, "function");
    assert_eq!(symbols[1].location.range.start.character, 15);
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
    assert_eq!(symbols[0].container_name.as_deref(), Some("mod_a"));
    assert!(symbols[0].location.document_path.ends_with("other.rs"));
    assert_eq!(symbols[0].range, symbols[0].location.range);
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
        Direction::Incoming,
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
