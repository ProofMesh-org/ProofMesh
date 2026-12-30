use super::{Host, AGENT, CHECKPOINT, MEMBER, PROOF_SUBMISSION};
use pm_service::planner::generate_entity_id;
use serde_json::{json, Value};

const TASK_MODULE: &str = "Conjectures.Area.Name";
const TASK_STATEMENT: &str = "theorem recovery : True";
const CHECKPOINT_SUBMISSION: &str = "checkpoint-recovery-1";

pub(super) async fn seed_task(host: &Host) -> (String, String) {
    let task_id = generate_entity_id("task").expect("generate task id");
    let node_id = generate_entity_id("node").expect("generate node id");
    let created = host
        .mcp(
            "Plan",
            "manage_task",
            json!({
                "action": "create",
                "task_id": task_id,
                "root_node_id": node_id,
                "module_name": TASK_MODULE,
                "frozen_statement": TASK_STATEMENT,
                "imports": ["Init"],
                "backend": "lean"
            }),
        )
        .await;
    assert_eq!(created["task_id"], task_id);
    (task_id, node_id)
}

pub(super) async fn claim(host: &Host, node_id: &str) -> Value {
    host.mcp(
        MEMBER,
        "claim_node",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "model_id": "gpt-6-luna",
            "model_family": "recovery-test",
            "harness": "pm-host-integration",
            "harness_version": "1"
        }),
    )
    .await
}

pub(super) async fn checkpoint(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "save_checkpoint",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "lease_epoch": lease_epoch,
            "version": 1,
            "checkpoint": CHECKPOINT,
            "submission_id": CHECKPOINT_SUBMISSION
        }),
    )
    .await
}

pub(super) async fn renew(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "manage_lease",
        json!({"action": "renew", "node_id": node_id, "agent_id": AGENT, "lease_epoch": lease_epoch}),
    )
    .await
}

pub(super) async fn submit_proof(host: &Host, node_id: &str, lease_epoch: i64) -> Value {
    host.mcp(
        MEMBER,
        "submit_proof",
        json!({
            "node_id": node_id,
            "agent_id": AGENT,
            "lease_epoch": lease_epoch,
            "submission_id": PROOF_SUBMISSION,
            "proof_body": "by trivial",
            "helpers": "",
            "imports": ["Init"],
            "input_tokens": 1,
            "output_tokens": 1
        }),
    )
    .await
}

pub(super) async fn assert_live_claim(host: &Host) {
    let snapshot = host.live().await;
    assert_eq!(
        snapshot["online"]["provers"]["active_leased_nodes"], 1,
        "{snapshot}"
    );
    let members = snapshot["online"]["provers"]["members"]
        .as_array()
        .expect("live prover members");
    let ada = members
        .iter()
        .find(|member| member["member"] == MEMBER)
        .expect("Ada in live snapshot");
    assert_eq!(ada["active_leased_nodes"], 1, "{snapshot}");
}
