use pm_domain::projects::{NewWork, ProjectAction};
use serde_json::{json, Value};

fn work(extra: Value) -> Value {
    let mut target = json!({
        "work_id": "child",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "kind": "theorem_node",
        "title": "Child theorem",
        "spec": {}
    });
    for (key, value) in extra.as_object().unwrap() {
        target
            .as_object_mut()
            .unwrap()
            .insert(key.clone(), value.clone());
    }
    target
}

fn action(value: Value) -> ProjectAction {
    ProjectAction::CreateWork(serde_json::from_value::<NewWork>(value).expect("work JSON"))
}

#[test]
fn accepts_legacy_source_and_multi_source_merge_work() {
    let legacy = work(json!({"source": {"delivery_id": "d1", "version": 1}}));
    let parsed = serde_json::from_value::<NewWork>(legacy.clone()).unwrap();
    assert_eq!(parsed.effective_sources().len(), 1);
    assert!(action(legacy).validate("lab").is_ok());

    let merge = work(json!({"sources": [
        {"delivery_id": "d1", "version": 1},
        {"delivery_id": "d2", "version": 2}
    ]}));
    let parsed = serde_json::from_value::<NewWork>(merge.clone()).unwrap();
    assert_eq!(parsed.effective_sources().len(), 2);
    assert!(action(merge).validate("lab").is_ok());
}

#[test]
fn rejects_ambiguous_or_duplicate_work_sources() {
    let both = work(json!({
        "source": {"delivery_id": "d1", "version": 1},
        "sources": [{"delivery_id": "d2", "version": 1}]
    }));
    assert_eq!(
        action(both).validate("lab").unwrap_err().to_string(),
        "invalid_project_request"
    );

    let duplicate = work(json!({"sources": [
        {"delivery_id": "d1", "version": 1},
        {"delivery_id": "d1", "version": 1}
    ]}));
    assert_eq!(
        action(duplicate).validate("lab").unwrap_err().to_string(),
        "invalid_project_request"
    );

    let too_many = work(json!({"sources": (0..65)
        .map(|index| json!({"delivery_id": format!("d{index}"), "version": 1}))
        .collect::<Vec<_>>()}));
    assert_eq!(
        action(too_many).validate("lab").unwrap_err().to_string(),
        "invalid_project_request"
    );

    let zero_version = work(json!({"source": {"delivery_id": "d1", "version": 0}}));
    assert_eq!(
        action(zero_version)
            .validate("lab")
            .unwrap_err()
            .to_string(),
        "invalid_project_request"
    );
}
