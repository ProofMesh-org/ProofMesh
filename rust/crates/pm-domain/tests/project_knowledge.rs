use pm_domain::projects::{NewKnowledgeEntry, ProjectAction, ProjectPage};
use serde_json::{json, Value};

fn entry() -> Value {
    json!({
        "entry_id": "barrier-1",
        "kind": "barrier",
        "title": "Parity barrier",
        "content": "A generic knowledge note",
        "tags": ["parity", "barrier"],
        "metadata": {"source": "synthetic"}
    })
}

fn record(value: Value) -> ProjectAction {
    ProjectAction::RecordKnowledge(
        serde_json::from_value::<NewKnowledgeEntry>(value).expect("knowledge entry JSON"),
    )
}

#[test]
fn accepts_generic_knowledge_entries_without_bench_specific_fields() {
    let action = record(entry());
    assert!(action.validate("research-lab").is_ok());

    let minimal = json!({
        "entry_id": "case-1",
        "kind": "case",
        "title": "Minimal",
        "content": "Only the generic fields"
    });
    let parsed = serde_json::from_value::<NewKnowledgeEntry>(minimal).expect("minimal entry");
    assert!(parsed.tags.is_empty());
    assert_eq!(parsed.metadata, json!({}));
}

#[test]
fn rejects_malformed_knowledge_entry_fields() {
    let mut cases = Vec::new();
    let mut value = entry();
    value["entry_id"] = json!("bad id");
    cases.push(value);
    let mut value = entry();
    value["kind"] = json!("bad kind");
    cases.push(value);
    let mut value = entry();
    value["title"] = json!("");
    cases.push(value);
    let mut value = entry();
    value["content"] = json!("x".repeat(64 * 1024 + 1));
    cases.push(value);
    let mut value = entry();
    value["tags"] = json!(vec!["tag"; 33]);
    cases.push(value);
    let mut value = entry();
    value["metadata"] = json!(["not", "an", "object"]);
    cases.push(value);

    for value in cases {
        let error = record(value).validate("research-lab").unwrap_err();
        assert_eq!(error.to_string(), "invalid_project_request");
    }

    let mut unknown = entry();
    unknown["extra"] = json!(true);
    assert!(serde_json::from_value::<NewKnowledgeEntry>(unknown).is_err());
}

#[test]
fn validates_knowledge_list_filters_and_pagination() {
    let page = ProjectPage::new(20, None).expect("page");
    let valid = ProjectAction::ListKnowledge {
        page,
        kind: Some("barrier".into()),
        tag: Some("vaughan".into()),
        query: Some("reflected shift".into()),
    };
    assert!(valid.validate("research-lab").is_ok());

    for (kind, tag, query) in [
        (Some("bad kind".to_string()), None, None),
        (None, Some(String::new()), None),
        (None, None, Some("x".repeat(513))),
    ] {
        let action = ProjectAction::ListKnowledge {
            page: ProjectPage::new(20, None).expect("page"),
            kind,
            tag,
            query,
        };
        assert_eq!(
            action.validate("research-lab").unwrap_err().to_string(),
            "invalid_project_request"
        );
    }
}
