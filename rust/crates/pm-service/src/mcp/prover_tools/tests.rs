use super::notices::parse_publish_notice_params;
use pm_domain::DomainError;
use serde_json::json;

#[test]
fn parse_publish_notice_params_validates_fields_and_secrets_in_service() {
    let params = parse_publish_notice_params(
        "Admin",
        &json!({
            "request_key": "k1",
            "body": "hello",
            "audience": "agent",
            "action": "focus",
            "task_id": "t1",
            "starts_at": 100.0,
        }),
        100.0,
    )
    .expect("valid notice params");
    assert_eq!(params.publisher, "Admin");
    assert_eq!(params.request_key, "k1");
    assert_eq!(params.task_id.as_deref(), Some("t1"));
    assert_eq!(params.starts_at, Some(100.0));

    let secret = format!("pmi_{}", "a".repeat(24));
    for bad in [
        json!({"request_key": "", "body": "x"}),
        json!({"request_key": "k", "body": "x", "audience": "bogus"}),
        json!({"request_key": "k", "body": "x", "audience": "human", "action": "pause"}),
        json!({"request_key": "k", "body": "x", "audience": "agent", "public": true}),
        json!({"request_key": "k", "body": "x", "audience": "agent", "action": "focus"}),
        json!({"request_key": "k", "body": secret}),
        json!({"request_key": "k", "body": "x", "starts_at": "bad"}),
    ] {
        assert!(
            matches!(
                parse_publish_notice_params("Admin", &bad, 100.0),
                Err(DomainError::BadRequest(_))
            ),
            "expected BadRequest for {bad}"
        );
    }
}
