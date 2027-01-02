use super::*;
use serde_json::json;

fn request(tool: &str, args: Value) -> CallToolRequestParam {
    serde_json::from_value(json!({"name":tool,"arguments":args})).unwrap()
}

fn render(tool: &str, mut body: Value) -> Value {
    let (_, view) = View::parse(&mut request(tool, json!({}))).unwrap();
    view.render(&mut body, Some("src/lib.rs"));
    body
}

#[test]
fn ambiguous_inputs_fail_before_dispatch() {
    for (tool, args) in [
        ("open_document", json!({"loc":"a.rs>1:0","text":"bad"})),
        (
            "close_document",
            json!({"document_path":"a.rs","loc":"b.rs"}),
        ),
        ("replace_document", json!({"loc":"a.rs","detail":false})),
        (
            "diagnostics",
            json!({"loc":"a.rs","document_paths":["b.rs"]}),
        ),
        ("hover", json!({"loc":"a.rs>1:0","range":"2:1-2:2"})),
        ("rename_symbol", json!({"loc":"a.rs>1:0","position":"2:1"})),
        ("batch", json!({"items":[{"method":"hover","loc":">1:0"}]})),
        (
            "batch",
            json!({"items":[{"method":"hover","detail":"full"}]}),
        ),
        ("analyzer_metrics", json!({"detail":"short"})),
    ] {
        assert!(View::parse(&mut request(tool, args)).is_err(), "{tool}");
    }
}

#[test]
fn loc_keeps_drive_letters_literal_separators_and_both_selection_endpoints() {
    let mut action = request("code_actions", json!({"loc":"D:/src/lib.rs>2:4"}));
    View::parse(&mut action).unwrap();
    assert_eq!(action.arguments.unwrap()["range"], "2:4-2:4");
    let loc = "src/a>b.rs>2:4-2:9";
    let mut resolve = request("resolve_code_action", json!({"loc":loc,"detail":"full"}));
    assert!(View::parse(&mut resolve).unwrap().1.full);
    let args = resolve.arguments.unwrap();
    assert_eq!(args["document_path"], "src/a>b.rs");
    assert_eq!(args["range"], "2:4-2:9");
    assert!(!args.contains_key("loc") && !args.contains_key("detail"));
}

#[test]
fn outline_keeps_missing_parents_and_external_locations() {
    let local = json!({"document_path":"src/lib.rs","range":"1:4-1:9"});
    let result = render(
        "document_symbols",
        json!({"data":[
            {"name":"api","kind":"module","depth":1,"container_name":"outer","location":local},
            {"name":"value","kind":"constant","depth":2,"container_name":"api","location":local},
            {"name":"other","kind":"method","location":{"document_path":"../other.rs","range":"3:0-3:5"}}
        ]}),
    );
    assert_eq!(
        result["data"],
        json!([
            {"name":"api","kind":"mod","depth":1,"parent":"outer","at":"1:4"},
            {"name":"value","kind":"const","depth":2,"at":"1:4"},
            {"name":"other","kind":"method","loc":"../other.rs>3:0-3:5"}
        ])
    );
}

#[test]
fn calls_keep_distinct_roots_site_chunks_and_page_boundaries() {
    let node = |path: &str| {
        json!({"name":"run","kind":"function",
        "location":{"document_path":path,"range":"1:3-1:6"}})
    };
    let (a, b, c) = (node("a.rs"), node("b.rs"), node("c.rs"));
    let page = json!({"truncated":true,"next_offset":4,"total":5});
    let result = render(
        "call_hierarchy",
        json!({"data":[
        {"direction":"incoming","from":b,"to":a,"from_ranges":["2:4-2:7"]},
        {"direction":"incoming","from":b,"to":a,"from_ranges":["3:4-3:7"]},
        {"direction":"incoming","from":a,"to":c,"from_ranges":[]},
        {"direction":"outgoing","from":a,"to":c,"from_ranges":["4:3-4:6"]}
    ],"page":page,"direction":"both","roots_truncated":true,"prepared":9}),
    );
    let groups = result["data"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["root"]["loc"], "a.rs>1:3-1:6");
    assert_eq!(groups[0]["in"][1]["sites"][0], "3:4-3:7");
    assert_eq!(groups[0]["out"][0]["sites"][0], "4:3-4:6");
    assert_eq!(groups[1]["root"]["loc"], "c.rs>1:3-1:6");
    assert_eq!(result["page"], page);
    assert_eq!(result["roots_truncated"], true);
    assert_eq!(result["prepared"], 9);
}

#[test]
fn incomplete_findings_and_nonroutine_execution_survive() {
    let execution = json!({"progress_phase":"completed","cancellation":{"requested":true}});
    let report = render(
        "diagnostics",
        json!({"execution":execution,"data":{
            "source":"saved","version":null,"errors":0,"reliable":false,"incomplete_reason":"disabled",
            "items":[{"document_path":"src/lib.rs","message":"check","code":null,"related_information":[
                {"location":{"document_path":"other.rs","range":"0:0-0:2"},"message":"related"}]},
                {"document_path":"other.rs","message":"another"}]
        }}),
    );
    assert_eq!(report["execution"], execution);
    assert_eq!(report["reliable"], false);
    assert_eq!(report["incomplete_reason"], "disabled");
    assert_eq!(
        report["items"][0],
        json!({"message":"check","related_information":[
        {"loc":"other.rs>0:0-0:2","message":"related"}]})
    );
    assert_eq!(report["items"][1]["document_path"], "other.rs");
}
