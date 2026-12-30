//! Pure unit tests for `#870` submission-key status projection and tool schema.
//! No `sqlx` or external verifier calls: layer gates scan `src/` test modules too.

use super::{job_readable, project_submission_status};
use crate::auth::AuthContext;
use crate::mcp::catalog::tools_for_role;
use crate::mcp::{tool_schema, McpSession};
use pm_domain::SubmissionExternalJobSnapshot;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const JOB_ID: &str = "vj_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn job_row(
    operation: &str,
    pending: bool,
    verifier_request_id: &str,
    result_json: Option<Value>,
) -> SubmissionExternalJobSnapshot {
    SubmissionExternalJobSnapshot {
        job_id: JOB_ID.to_string(),
        operation: operation.to_string(),
        status: if pending {
            "QUEUED".into()
        } else {
            "DONE".into()
        },
        pending,
        node_id: "parent-1".into(),
        node_version: 1,
        lease_epoch: 3,
        submission_id: "sub-1".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        explicit_submission: true,
        result_json: result_json.map(|v| v.to_string()),
        verifier_request_id: verifier_request_id.to_string(),
    }
}

fn decomp_receipt() -> Value {
    json!({
        "node_id": "parent-1",
        "task_id": "task-1",
        "version": 1,
        "lease_epoch": 3,
        "status": "DECOMPOSED",
        "children": [
            {"node_id": "child_a", "hole_name": null, "leaf_check": "UNVERIFIED"},
            {"node_id": "child_b", "hole_name": "h_b", "leaf_check": "UNVERIFIED"}
        ],
        "shared_child_ids": ["shared_x"],
        "kept_claim": null,
        "keep_status": null,
        "keep_reason": null,
        "replayed": false
    })
}

#[test]
fn not_found_and_in_flight_statuses_follow_evidence() {
    let (status, ids, result) = project_submission_status("submit_refinement", None, None);
    assert_eq!(status, "not_found");
    assert!(ids.is_none());
    assert!(result.is_null());

    // Local reservation placeholder (`pending-...`) means enqueue not yet confirmed.
    let local_reservation = job_row("submit_refinement", true, "pending-0123456789abcdef", None);
    let (status, ids, result) =
        project_submission_status("submit_refinement", Some(&local_reservation), None);
    assert_eq!(status, "queued");
    assert!(ids.is_none());
    assert!(result.is_null());

    // Attached external request ID with pending=true means dispatched and in flight,
    // even though external_verification_jobs.status stays the legacy string QUEUED.
    let attached = job_row("submit_refinement", true, "pmjob-0123456789abcdef", None);
    assert_eq!(attached.status, "QUEUED");
    let (status, ids, result) =
        project_submission_status("submit_refinement", Some(&attached), None);
    assert_eq!(status, "running");
    assert!(ids.is_none());
    assert!(result.is_null());
}

#[test]
fn settled_failure_and_job_only_success_mapping() {
    for (exec_class, retryable) in [
        ("PROOF_REJECTED", false),
        ("ENV_FAULT", true),
        ("LEASE_CONFLICT", false),
    ] {
        let failed = job_row(
            "submit_refinement",
            false,
            "pmjob-deadbeef",
            Some(json!({
                "ok": false,
                "verified": false,
                "execution_class": exec_class,
                "retryable": retryable,
                "error": "glue verification did not land"
            })),
        );
        let (status, ids, result) =
            project_submission_status("submit_refinement", Some(&failed), None);
        assert_eq!(status, "failed", "{exec_class}");
        assert!(ids.is_none());
        assert_eq!(result["ok"], false);
        assert_eq!(result["execution_class"], exec_class);
        assert_eq!(result["retryable"], retryable);
    }

    // Settled without any success verdict (e.g. missing result_json) is failed, not pending.
    let empty_done = job_row("submit_refinement", false, "pmjob-deadbeef", None);
    let (status, ids, _) = project_submission_status("submit_refinement", Some(&empty_done), None);
    assert_eq!(status, "failed");
    assert!(ids.is_none());

    // Implicit submission (no submission_receipts row) settles via job result_json;
    // shared_child_ids are never part of newly created child_node_ids.
    let implicit_done = job_row(
        "submit_refinement",
        false,
        "pmjob-ok",
        Some(json!({
            "ok": true,
            "verified": true,
            "decomposition": {
                "node_id": "parent-1",
                "status": "DECOMPOSED",
                "children": [{"node_id": "new_c1"}, {"node_id": "new_c2"}],
                "shared_child_ids": ["shared_existing"]
            }
        })),
    );
    let (status, ids, result) =
        project_submission_status("submit_refinement", Some(&implicit_done), None);
    assert_eq!(status, "succeeded");
    assert_eq!(
        ids.unwrap(),
        vec!["new_c1".to_string(), "new_c2".to_string()]
    );
    assert_eq!(result["ok"], true);
}

#[test]
fn success_receipt_wins_and_excludes_shared_children() {
    let receipt = decomp_receipt().to_string();
    let expected_receipt_value: Value = serde_json::from_str(&receipt).unwrap();

    // Even a still-pending job row is superseded by the committed receipt.
    let stale_pending = job_row("submit_refinement", true, "pending-111", None);
    let (status, ids, pending_job_result) =
        project_submission_status("submit_refinement", Some(&stale_pending), Some(&receipt));
    assert_eq!(status, "succeeded");
    assert_eq!(
        ids.clone().unwrap(),
        vec!["child_a".to_string(), "child_b".to_string()]
    );
    assert_eq!(pending_job_result, expected_receipt_value);

    // A stale/non-authoritative failure result_json never overrides a committed receipt,
    // and `result` is the receipt payload itself (not the stale job result).
    let stale_failed = job_row(
        "submit_refinement",
        false,
        "pmjob-222",
        Some(json!({"ok": false, "error": "stale failure", "execution_class": "ENV_FAULT"})),
    );
    let (status, ids, failed_job_result) =
        project_submission_status("submit_refinement", Some(&stale_failed), Some(&receipt));
    assert_eq!(status, "succeeded");
    assert_eq!(
        ids.unwrap(),
        vec!["child_a".to_string(), "child_b".to_string()]
    );
    assert_eq!(failed_job_result["status"], "DECOMPOSED");
    assert_eq!(failed_job_result["node_id"], "parent-1");
    assert_eq!(
        failed_job_result["children"].as_array().map(Vec::len),
        Some(2)
    );
    assert!(failed_job_result.get("ok").is_none(), "{failed_job_result}");
    assert!(
        failed_job_result.get("error").is_none(),
        "stale job error must not leak into result: {failed_job_result}"
    );
    assert!(
        failed_job_result.get("execution_class").is_none(),
        "{failed_job_result}"
    );
    assert!(
        failed_job_result.get("decomposition").is_none(),
        "{failed_job_result}"
    );

    // Receipt-only row (e.g. mock backend or direct commit without external job row)
    // has the exact same result payload shape as receipt+job success.
    let (status, ids, receipt_only_result) =
        project_submission_status("submit_refinement", None, Some(&receipt));
    assert_eq!(status, "succeeded");
    assert_eq!(
        ids.unwrap(),
        vec!["child_a".to_string(), "child_b".to_string()]
    );
    assert_eq!(receipt_only_result["status"], "DECOMPOSED");
    assert_eq!(receipt_only_result, failed_job_result);
    assert_eq!(receipt_only_result, pending_job_result);

    // Leaf proof receipts generate no child nodes and use the receipt as result
    // even when a stale failed job row exists.
    let proof_receipt =
        json!({"node_id": "leaf-1", "status": "VERIFIED", "replayed": false}).to_string();
    let (status, ids, result) =
        project_submission_status("submit_proof", None, Some(&proof_receipt));
    assert_eq!(status, "succeeded");
    assert_eq!(ids, Some(Vec::new()));
    assert_eq!(result["status"], "VERIFIED");
    let leaf_stale_job = job_row(
        "submit_proof",
        false,
        "pmjob-leaf-stale",
        Some(json!({"ok": false, "execution_class": "PROOF_REJECTED"})),
    );
    let (status, ids, leaf_result) =
        project_submission_status("submit_proof", Some(&leaf_stale_job), Some(&proof_receipt));
    assert_eq!(status, "succeeded");
    assert_eq!(ids, Some(Vec::new()));
    assert_eq!(leaf_result, result);
}

#[test]
fn job_readable_preserves_member_and_instance_boundaries() {
    let ada_session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    assert!(job_readable(&ada_session, Some("Ada"), None));
    assert!(!job_readable(&ada_session, Some("Bob"), None));

    let mut instance_session = ada_session.clone();
    instance_session.auth.instance_enabled = Some(true);
    instance_session.auth.agent_id = Some("Ada:slot-1".into());
    instance_session.instance_session = Some("inst-hash-1".into());
    assert!(job_readable(
        &instance_session,
        Some("Ada"),
        Some("inst-hash-1")
    ));
    assert!(!job_readable(
        &instance_session,
        Some("Ada"),
        Some("inst-hash-2")
    ));
    assert!(!job_readable(
        &instance_session,
        Some("Bob"),
        Some("inst-hash-1")
    ));
}

#[test]
fn get_verification_job_schema_and_tool_count_gates() {
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let def = tool_schema::definition("get_verification_job", &session);
    let schema = &def["inputSchema"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["required"], json!([]), "{schema}");
    let props = schema["properties"].as_object().expect("properties object");
    for key in [
        "job_id",
        "operation",
        "node_id",
        "lease_epoch",
        "submission_id",
        "agent_id",
    ] {
        assert!(props.contains_key(key), "missing property {key}");
        assert!(
            props[key]["type"].as_str().is_some_and(|t| !t.is_empty()),
            "{key} must declare a single string type: {}",
            props[key]
        );
    }
    assert_eq!(props["operation"]["type"], "string");
    assert_eq!(
        props["operation"]["enum"],
        json!([
            "submit_refinement",
            "submit_skeleton",
            "submit_proof",
            "verify_draft"
        ])
    );
    assert_eq!(props["lease_epoch"]["type"], "integer");
    assert!(
        !props.contains_key("mode"),
        "lookup takes internal operation, not mode"
    );

    // Tool and operation descriptions document the internal stored operation mapping.
    let tool_desc = def["description"].as_str().unwrap_or_default();
    let op_desc = props["operation"]["description"]
        .as_str()
        .unwrap_or_default();
    for needle in [
        "submit_proof",
        "final",
        "draft",
        "verify_draft",
        "refinement",
        "submit_refinement",
        "skeleton",
        "submit_skeleton",
        "decompose_node",
    ] {
        assert!(
            tool_desc.contains(needle),
            "tool description missing {needle}"
        );
        assert!(
            op_desc.contains(needle),
            "operation description missing {needle}"
        );
    }

    // Unbound host sessions keep job_id-only calls valid (agent_id not forced into required),
    // while ordinary write tools still get agent_id auto-required by the shared rule.
    let unbound = McpSession::from_auth(AuthContext {
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let unbound_job = tool_schema::definition("get_verification_job", &unbound);
    assert_eq!(unbound_job["inputSchema"]["required"], json!([]));
    let unbound_submit = tool_schema::definition("submit_proof", &unbound);
    assert!(unbound_submit["inputSchema"]["required"]
        .as_array()
        .expect("submit_proof required array")
        .contains(&json!("agent_id")));

    // Canonical 13 / 15 tool count gates stay intact (no new MCP tool added).
    let prover_tools = tools_for_role("prover", false, false);
    let planner_tools = tools_for_role("planner", false, true);
    assert_eq!(prover_tools.len(), 13);
    assert_eq!(planner_tools.len(), 15);
    assert_eq!(
        prover_tools
            .iter()
            .filter(|name| **name == "get_verification_job")
            .count(),
        1
    );
}

#[test]
fn import_hints_opt_in_is_strict_and_draft_only() {
    use super::{
        decode_proof_delivery_command,
        ProofDeliveryOperation::{SubmitProof, VerifyDraft},
    };
    let mut args = json!({"node_id":"n", "proof_body":"by trivial"});
    assert!(
        !decode_proof_delivery_command(VerifyDraft, &args)
            .unwrap()
            .auto_narrow_init
    );
    args["auto_narrow_init"] = json!("true");
    assert!(decode_proof_delivery_command(VerifyDraft, &args).is_err());
    args["auto_narrow_init"] = json!(true);
    assert!(
        decode_proof_delivery_command(VerifyDraft, &args)
            .unwrap()
            .auto_narrow_init
    );
    assert!(decode_proof_delivery_command(SubmitProof, &args).is_err());
    for imports in [
        json!([]),
        json!(["Mathlib"]),
        json!(["Mathlib.Tactic.Ring"]),
    ] {
        args["imports"] = imports;
        assert!(decode_proof_delivery_command(VerifyDraft, &args).is_err());
    }
}
