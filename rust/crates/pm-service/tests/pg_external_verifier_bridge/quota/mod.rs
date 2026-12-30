//! #1353. Real PG transactions and the production MCP dispatcher. Only the
//! Verifier endpoint is simulated. Each test owns its schema.
use super::*;
use pm_data::LeaseReclaimer;
use pm_domain::{ClaimCandidate, ClaimNextNodeRequest};
use pm_service::account::ProverInstanceService;

fn service(r: &BridgeRig, enabled: bool) -> McpService<PgRepositories> {
    McpService::new(
        r.repo.clone(),
        McpConfig {
            release_after_submit: enabled,
            max_active_leases_per_member: Some(4),
            ..Default::default()
        }
        .with_external_verifier(r.bridge.clone()),
    )
}

fn claim(node: &str, member: &str, slot: &str, now: f64) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node.into(),
        agent_id: format!("{member}:{slot}"),
        member_key: member.into(),
        now,
        lease_ttl_seconds: 7200.,
        initial_activity_ttl_seconds: 7200.,
        max_active_leases_per_member: Some(4),
        ..Default::default()
    }
}

fn release(id: &str) -> Value {
    json!({"action":"release_after_submit","job_id":id})
}

async fn final_job(s: &McpService<PgRepositories>, node: &str, slot: &str) -> Value {
    let mut args = mcp_submit_args(
        node,
        &format!("Ada:{slot}"),
        "by trivial",
        Some(1),
        Some("final"),
    );
    if slot == "1" {
        args["mode"] = json!("final");
    }
    assert_tool_ok_json(
        &mcp_call_tool(
            s,
            &prover_session("Ada", slot),
            "submit_proof",
            args,
            T0 + 1.,
        )
        .await,
    )
}

pub(super) async fn assert_locked(r: &BridgeRig, node: &str, now: f64) {
    for (member, force) in [("Ada", false), ("Bob", false), ("Planner", true)] {
        let mut req = claim(node, member, "other", now);
        req.max_active_leases_per_member = None;
        req.force_takeover = force;
        req.planner_override = force;
        assert!(
            matches!(r.repo.claim_node(&req,&|_|true).await, Err(DataError::Conflict(m)) if m.contains("VERIFYING"))
        );
    }
    let req = ClaimNextNodeRequest {
        candidates: vec![ClaimCandidate {
            node_id: node.into(),
            version: 1,
        }],
        agent_id: "Bob:1".into(),
        member_key: "Bob".into(),
        now,
        lease_ttl_seconds: 60.,
        initial_activity_ttl_seconds: 60.,
        ..Default::default()
    };
    assert!(r.repo.claim_next_node(&req).await.unwrap().is_none());
    assert_eq!(
        r.repo
            .get_lease_status(node, None, now)
            .await
            .unwrap()
            .unwrap()
            .status,
        "VERIFYING"
    );
}

// Preserve the quota:: prefix for these tests.
include!("slots.rs");
include!("release.rs");
include!("settlement.rs");
include!("../quota_fences.rs");
