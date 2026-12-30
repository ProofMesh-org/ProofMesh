use super::*;

#[test]
fn redacts_tokens_dsn_and_bidi() {
    let long_pm = format!("pm_{}", "z".repeat(43));
    let raw = format!(
        "Authorization: BEARER secret123 dsn=postgresql://pm:topsecret@10.0.0.2:5432/db \
         sess=pm_web_abcdef123456 pat=pmt_987654321 agent=pm_agent_xyz123 inst=pm_inst_uvw456 \
         raw={long_pm} table=pm_projects \u{202e}hi"
    );
    let scrubbed = redact_checkpoint_text(&raw);
    for leaked in [
        "secret123",
        "topsecret",
        "abcdef123456",
        "987654321",
        "xyz123",
        "uvw456",
        &long_pm,
    ] {
        assert!(!scrubbed.contains(leaked), "leaked {leaked}: {scrubbed}");
    }
    assert!(!scrubbed.contains('\u{202e}'));
    assert!(scrubbed.contains("postgresql://pm:<REDACTED>@10.0.0.2:5432/db"));
    assert!(scrubbed.contains("table=pm_projects"));
}

#[test]
fn checkpoint_event_serializes_with_sanitized_detail() {
    let ev = CheckpointEvent::new("data", "prover_mcp", "mcp.claim.done")
        .outcome(CheckpointOutcome::Ok)
        .elapsed_ms(12.345)
        .node_id(Some("n_1"))
        .lease_epoch(Some(2))
        .anomaly("init_deadline_uncapped")
        .anomaly("init_deadline_uncapped")
        .detail_kv("token", Value::String("raw-secret".into()))
        .detail_kv("safe", Value::Bool(true));
    let line = ev.to_json_line();
    let parsed: Value = serde_json::from_str(&line).expect("valid json");
    assert_eq!(parsed["schema"], CHECKPOINT_SCHEMA);
    assert_eq!(parsed["stage"], "mcp.claim.done");
    assert_eq!(parsed["elapsed_ms"], 12.35);
    assert_eq!(parsed["anomaly_flags"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["detail"]["token"], "<REDACTED>");
    assert_eq!(parsed["detail"]["safe"], true);
}
