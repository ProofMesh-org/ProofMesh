//! End-to-end PostgreSQL 16 integration tests for the native replan lifecycle:
//! - `replan_node(action="propose")` (`propose_replan`) with trusted Lean glue check
//! - `replan_node(action="list")` (`list_replan_proposals`) returning full review fields
//! - Retired MCP review tool rejection and proposal review via `PlannerWriteService`
//! - Stale proposal auto-superseding without wasting a Lean verifier call
//! - Child-preserving `replan_node(action="execute")` (`keep_children` + `shared_child_ids` + `child_specs`)
//! - Externally shared descendant protection & bare `replan_node` superseding pending proposals

use async_trait::async_trait;
use pm_data::{NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{ClaimNodeRequest, DomainError, PlannerActor};
use pm_service::auth::AuthContext;
use pm_service::mcp::planner_tools::RepositoryPlannerTools;
use pm_service::mcp::{McpConfig, McpOutcome, McpService, McpSession};
use pm_service::planner::PlannerWriteService;
use pm_service::verifier::{
    ExternalVerifierApi, ExternalVerifierBridge, TrustedJobStatus, VerifierLeanPayload,
    VerifierRequestEnvelope,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[path = "pg_replan_lifecycle/durable.rs"]
mod durable;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_replan_lc_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

struct MockTrustedApi {
    probe_barrier: Option<tokio::sync::Barrier>,
    status: Mutex<TrustedJobStatus>,
    payloads: Mutex<Vec<VerifierLeanPayload>>,
    requests: Mutex<Vec<VerifierRequestEnvelope>>,
}

impl MockTrustedApi {
    fn passing() -> Self {
        Self {
            probe_barrier: None,
            status: Mutex::new(TrustedJobStatus::Completed {
                outcome: "passed".into(),
                trusted: true,
                failure_class: None,
                verified: true,
                receipt_json: json!({"verified": true}),
            }),
            payloads: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn set_status(&self, next: TrustedJobStatus) {
        *self.status.lock().unwrap() = next;
    }

    fn enqueue_count(&self) -> usize {
        self.payloads.lock().unwrap().len()
    }

    fn last_source(&self) -> String {
        self.payloads
            .lock()
            .unwrap()
            .last()
            .map(|payload| payload.source.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ExternalVerifierApi for MockTrustedApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        self.requests.lock().unwrap().push(payload.request.clone());
        self.payloads.lock().unwrap().push(payload.clone());
        Ok("enqueued".into())
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Ok("enqueued".into())
    }

    async fn probe_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if let Some(barrier) = &self.probe_barrier {
            barrier.wait().await;
            barrier.wait().await;
        }
        self.poll_trusted_status(request).await
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if !self.requests.lock().unwrap().contains(request) {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        Ok(self.status.lock().unwrap().clone())
    }
}

async fn call_tool(
    service: &McpService<PgRepositories>,
    session: &McpSession,
    name: &str,
    args: Value,
    now: f64,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": args}
    });
    let McpOutcome::Reply(resp) = service.dispatch(session, &req, now).await else {
        panic!("expected MCP reply");
    };
    resp
}

fn decode_tool_json(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    serde_json::from_str(text).unwrap_or_else(|e| panic!("invalid JSON {text:?}: {e}"))
}

#[path = "pg_replan_lifecycle/task_status.rs"]
mod task_status;

#[tokio::test]
async fn bare_reset_replays_after_a_new_claim_and_checks_new_operations() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner)
         VALUES ('t', 'Demo.Replay', 'True', '[]', 'lean', 'Lead')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, statement, imports, replan_count)
         VALUES ('t', 'leaf', 'True', '[]', 0), ('t', 'last', 'True', '[]', 4)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let session = McpSession::from_auth(AuthContext {
        member_id: Some("Lead".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"))),
    );
    let reset = |args, now| call_tool(&service, &session, "replan_node", args, now);
    let args = json!({"node_id":"leaf","operation_id":"reset-1","expected_version":1});
    let first = reset(args.clone(), 99.0).await;
    assert_eq!(first["result"]["isError"], false, "{first}");
    let first_body = decode_tool_json(&first);
    assert_eq!(first_body["version"], 2);
    assert_eq!(first_body["replanned_at"], 99.0);
    let lease = repo
        .claim_node(
            &ClaimNodeRequest {
                node_id: "leaf".into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "model".into(),
                model_family: "family".into(),
                harness: "cli".into(),
                now: 100.0,
                lease_ttl_seconds: 600.0,
                allowed_tiers: vec!["S".into(), "A".into(), "B".into(), "C".into()],
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();
    // Simulate losing the response. Replay must return the old timestamp
    // despite a different lease epoch and an obsolete expected version.
    let mut replay = args.clone();
    replay["action"] = json!("execute");
    let again = reset(replay, 101.0).await;
    assert_eq!(decode_tool_json(&again), first_body);

    for (invalid, message) in [
        (
            json!({"node_id":"leaf","operation_id":"reset-1","expected_version":2}),
            "operation_id",
        ),
        (
            json!({"node_id":"leaf","operation_id":"reset-2","expected_version":1}),
            "expected_version",
        ),
        (
            json!({"node_id":"leaf","expected_version":1}),
            "expected_version",
        ),
        (
            json!({"node_id":"leaf","operation_id":"bad id"}),
            "operation_id",
        ),
        (
            json!({"node_id":"leaf","glue_proof":"exact h","operation_id":"reset-1"}),
            "operation_id",
        ),
    ] {
        let reply = reset(invalid, 102.0).await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message),
            "{reply}"
        );
    }
    sqlx::query("UPDATE tasks SET owner_planner='Other' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let denied = reset(args.clone(), 103.0).await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    sqlx::query("UPDATE tasks SET owner_planner='Lead' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let row: (i32, i32, String, String, i32, String, Option<f64>) = sqlx::query_as(
        "SELECT n.version, n.replan_count, n.status, n.claimed_by, n.lease_epoch, s.outcome, s.ended_at
         FROM nodes n JOIN contribution_sessions s USING (task_id, node_id, lease_epoch)
         WHERE n.node_id='leaf'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            2,
            1,
            "LEASED".into(),
            "Ada:1".into(),
            lease.lease_epoch,
            "ACTIVE".into(),
            None
        )
    );

    // A rejected stale operation didn't consume the ID. An intentional
    // reset against the current version still closes the active session.
    let next = reset(
        json!({"node_id":"leaf","operation_id":"reset-2","expected_version":2}),
        104.0,
    )
    .await;
    assert_eq!(decode_tool_json(&next)["version"], 3);
    assert_eq!(decode_tool_json(&reset(args, 105.0).await), first_body);
    let outcome: String =
        sqlx::query_scalar("SELECT outcome FROM contribution_sessions WHERE node_id='leaf'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(outcome, "FORCE_RELEASED");

    // An ID alone also deduplicates concurrent requests at the replan limit.
    let last = json!({"node_id":"last","operation_id":"final"});
    let (a, b) = tokio::join!(reset(last.clone(), 110.0), reset(last, 111.0));
    assert_eq!(a["result"]["isError"], false, "{a}");
    assert_eq!(b["result"]["isError"], false, "{b}");
    assert_eq!(decode_tool_json(&a), decode_tool_json(&b));
    let counts: (i32, i64) = sqlx::query_as(
        "SELECT replan_count, (SELECT COUNT(*) FROM submission_receipts WHERE operation='replan_node')
         FROM nodes WHERE node_id='last'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (5, 3));
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn full_native_replan_proposal_and_child_preserving_execution_lifecycle() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };

    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner, co_planners)
         VALUES ('t-replan', 'Demo.Replan', 'theorem root_goal : True', '[\"Mathlib\"]', 'lean', 'PlanLead', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, version, replan_count) VALUES
         ('t-replan', 'n_root', NULL, 'DECOMPOSED', 'theorem root_goal : True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_keep', 'n_root', 'VERIFIED', 'True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_drop', 'n_root', 'LEASED', 'True', '[\"Mathlib\"]', 1, 0),
         ('t-replan', 'n_ext_shared', NULL, 'VERIFIED', 'True', '[\"Mathlib\"]', 1, 0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id, node_id, node_version, lease_epoch, agent_id, member_key, started_at, last_activity_at, outcome)
         VALUES ('t-replan', 'n_drop', 1, 1, 'Bob:1', 'Bob', 10.0, 20.0, 'ACTIVE')",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let prover_session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let planner_session = McpSession::from_auth(AuthContext {
        member_id: Some("PlanLead".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let planner_actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("PlanLead".into()),
    };

    // 1. Fail closed when external verifier is not configured.
    let unwired_service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(Arc::new(RepositoryPlannerTools::new(repo.clone(), "lean"))),
    );
    let unwired_resp = call_tool(
        &unwired_service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True"}],
            "glue_proof": "exact n_keep",
            "rationale": "keep verified branch and replace stalled branch"
        }),
        100.0,
    )
    .await;
    assert_eq!(unwired_resp["result"]["isError"], true, "{unwired_resp}");
    assert!(
        unwired_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("external verifier is not configured"),
        "{unwired_resp}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    // Wire mock trusted verifier bridge into MCP + PlannerTools + PlannerWriteService.
    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge.clone()),
    );
    let planner_svc = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge.clone());

    // 2. Prover cannot set min_tier in child_specs.
    let min_tier_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n_root",
            "child_specs": [{"node_id": "n_bad_tier", "statement": "True", "min_tier": "S"}],
            "glue_proof": "exact n_bad_tier",
            "rationale": "prover should not set min_tier"
        }),
        101.0,
    )
    .await;
    assert_eq!(min_tier_resp["error"]["code"], -32003, "{min_tier_resp}");

    // 3. Rejected Lean glue proof surfaces diagnostics and inserts 0 rows.
    api.set_status(TrustedJobStatus::Completed {
        outcome: "failed".into(),
        trusted: true,
        failure_class: Some("proof_rejected".into()),
        verified: false,
        receipt_json: json!({"detail": "unknown identifier 'missing_lemma'"}),
    });
    let rejected_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True"}],
            "glue_proof": "exact missing_lemma",
            "rationale": "bad glue test"
        }),
        102.0,
    )
    .await;
    assert_eq!(rejected_resp["result"]["isError"], true, "{rejected_resp}");
    let rejected_body = decode_tool_json(&rejected_resp);
    assert_eq!(rejected_body["ok"], false);
    assert_eq!(rejected_body["verified"], false);
    assert!(rejected_body["diagnostic"]
        .as_str()
        .unwrap()
        .contains("missing_lemma"));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);

    // 4. Valid Lean glue proposal inserts full PENDING row and list returns all fields.
    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
    let propose_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_new_1", "statement": "True", "difficulty": "hard"}],
            "glue_proof": "by exact n_keep",
            "glue_helpers": "lemma aux_glue : True := trivial",
            "rationale": "preserve verified n_keep and replace n_drop",
            "model_id": "gemini-4-neon",
            "harness": "antigravity"
        }),
        105.0,
    )
    .await;
    assert_eq!(propose_resp["result"]["isError"], false, "{propose_resp}");
    let proposed = decode_tool_json(&propose_resp);
    let p1_id = proposed["proposal_id"].as_str().unwrap().to_string();
    assert!(p1_id.starts_with("rp_"), "{proposed}");
    assert_eq!(proposed["status"], "PENDING");
    assert_eq!(proposed["target_version"], 1);
    let assembled_src = api.last_source();
    assert!(
        assembled_src.contains("n_keep") && assembled_src.contains("n_new_1"),
        "expected both kept and new children bound in Lean glue source:\n{assembled_src}"
    );

    // Propose a competing PENDING proposal on the same node from a second prover.
    let prover2_session = McpSession::from_auth(AuthContext {
        member_id: Some("Grace".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let propose2_resp = call_tool(
        &service,
        &prover2_session,
        "replan_node",
        json!({
            "action": "propose",
            "target_node_id": "n_root",
            "keep_children": ["n_keep"],
            "child_specs": [{"node_id": "n_alt_1", "statement": "True"}],
            "glue_proof": "by exact n_keep",
            "rationale": "competing proposal"
        }),
        106.0,
    )
    .await;
    assert_eq!(propose2_resp["result"]["isError"], false, "{propose2_resp}");
    let p2_id = decode_tool_json(&propose2_resp)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Background reclaim running between propose and approve MUST keep
    // version-matching PENDING proposals targeting DECOMPOSED nodes.
    pm_data::LeaseReclaimer::reclaim_if_leader(&repo, 106.5)
        .await
        .unwrap();

    // `replan_node(action="list")` returns full proposal details.
    let list_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-replan", "status": "PENDING"}),
        107.0,
    )
    .await;
    assert_eq!(list_resp["result"]["isError"], false, "{list_resp}");
    let listed = decode_tool_json(&list_resp);
    let proposals = listed["proposals"].as_array().unwrap();
    assert_eq!(proposals.len(), 2);
    let p1_row = proposals
        .iter()
        .find(|p| p["proposal_id"] == p1_id)
        .expect("p1 listed");
    assert_eq!(p1_row["keep_children"], json!(["n_keep"]));
    assert_eq!(p1_row["child_specs"][0]["node_id"], "n_new_1");
    assert_eq!(p1_row["glue_proof"], "by exact n_keep");
    assert_eq!(p1_row["glue_helpers"], "lemma aux_glue : True := trivial");
    assert_eq!(p1_row["proposer_model_id"], "gemini-4-neon");
    assert_eq!(p1_row["proposer_tier"], "S");
    assert_eq!(p1_row["proposer_harness"], "antigravity");

    // The author has since gained review privileges in another session. Neither
    // decision is allowed, even for an administrator or a case variant of the ID.
    assert_eq!(p1_row["proposer_member"], "Ada");
    let before_self_review = api.enqueue_count();
    let author = PlannerActor {
        role: "admin".into(),
        member_id: Some("aDa".into()),
    };
    let approval = planner_svc
        .approve_replan_proposal(&author, Some("t-replan"), &p1_id, "", 107.5)
        .await;
    assert!(matches!(approval, Err(DomainError::Forbidden(s)) if s == "self_review_forbidden"));
    let rejection = planner_svc
        .reject_replan_proposal_for_task(
            &author,
            Some("t-replan"),
            pm_domain::RejectReplanProposalInput {
                proposal_id: p1_id.clone(),
                review_note: "own proposal".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            107.6,
        )
        .await;
    assert!(matches!(rejection, Err(DomainError::Forbidden(s)) if s == "self_review_forbidden"));
    assert_eq!(api.enqueue_count(), before_self_review);

    // Wrong task_id on HTTP-style approve returns NotFound.
    let wrong_task = planner_svc
        .approve_replan_proposal(&planner_actor, Some("other-task"), &p1_id, "ok", 108.0)
        .await;
    assert!(matches!(wrong_task, Err(DomainError::NotFound(_))));

    // 5. Review is no longer a public MCP tool. Approve via the Web route's planner service.
    let retired_review = call_tool(
        &service,
        &planner_session,
        "review_replan_proposal",
        json!({"proposal_id": p1_id, "decision": "approve"}),
        109.0,
    )
    .await;
    assert_eq!(retired_review["error"]["code"], -32602, "{retired_review}");

    // Simulate a slow worker and a retry from an independent Host. Keep the
    // original proposal, lease, verified sibling and version until a signed pass.
    let before = api.enqueue_count();
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let pending = planner_svc
        .approve_replan_proposal(&planner_actor, Some("t-replan"), &p1_id, "", 109.1)
        .await
        .unwrap();
    assert_eq!(pending["error_code"], "REPLAN_VERIFICATION_PENDING");
    assert_eq!(pending["proposal_id"], p1_id);
    assert_eq!(pending["proposal_status"], "PENDING");
    assert_eq!(pending["retryable"], true);
    assert_eq!(api.enqueue_count(), before + 1);
    let req = api.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(pending["request_id"], req.request_id);
    assert_eq!(req.delivery_id, req.request_id);

    api.set_status(TrustedJobStatus::Pending {
        state: "leased".into(),
    });
    let restarted = PlannerWriteService::new(repo.clone()).with_external_verifier(Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone()),
    ));
    let second = restarted
        .approve_replan_proposal(&planner_actor, Some("t-replan"), &p1_id, "new note", 109.2)
        .await
        .unwrap();
    assert_eq!(pending, second);
    assert_eq!(api.enqueue_count(), before + 1);
    let state: (String, i32, String, String) = sqlx::query_as(
        "SELECT p.status, n.version, k.status, d.status FROM replan_proposals p
         JOIN nodes n ON n.node_id = p.target_node_id
         JOIN nodes k ON k.node_id = 'n_keep'
         JOIN nodes d ON d.node_id = 'n_drop'
         WHERE p.proposal_id = $1",
    )
    .bind(&p1_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        state,
        ("PENDING".into(), 1, "VERIFIED".into(), "LEASED".into())
    );

    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
    let approved = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-replan"),
            &p1_id,
            "clean decomposition",
            110.0,
        )
        .await
        .expect("direct planner approval");
    assert_eq!(api.enqueue_count(), before + 1);
    assert_eq!(approved["status"], "DECOMPOSED");
    assert_eq!(approved["version"], 2);
    assert_eq!(approved["proposal_status"], "APPROVED");
    assert_eq!(approved["kept_children"], json!(["n_keep"]));
    assert_eq!(approved["pruned_children"], json!(["n_drop"]));
    assert_eq!(approved["new_children"], json!(["n_new_1"]));

    // Check DB invariants: n_keep stays VERIFIED, n_drop is PRUNED, active session released,
    // n_new_1 is OPEN, p1 is APPROVED, competing p2 is SUPERSEDED.
    let keep_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_keep'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(keep_status, "VERIFIED");
    let drop_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_drop'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(drop_status, "PRUNED");
    let sess_outcome: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'n_drop' LIMIT 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(sess_outcome, "FORCE_RELEASED");
    let new_status: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'n_new_1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(new_status, "OPEN");
    let p2_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p2_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p2_status, "SUPERSEDED");

    // 6. Stale proposal targeting v1 (while n_root is now v2) auto-supersedes without Lean call.
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES (
             'rp_stale_v1', 't-replan', 'n_root', 'Ada',
             'PENDING', '[\"n_keep\"]', '[]', '[]',
             'exact n_keep', '', 'old v1 proposal', 1, 100.0
         )",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let before_enqueues = api.enqueue_count();
    let stale_err = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-replan"),
            "rp_stale_v1",
            "try stale",
            115.0,
        )
        .await;
    assert!(
        matches!(stale_err, Err(DomainError::Conflict(_))),
        "{stale_err:?}"
    );
    assert_eq!(
        api.enqueue_count(),
        before_enqueues,
        "stale proposal must not dispatch to Lean verifier"
    );
    let stale_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp_stale_v1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stale_status, "SUPERSEDED");

    // 7. Child-preserving `replan_node(action="execute")` with shared_child_ids & external-share guard.
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports)
         VALUES ('t-replan', 'n_outside', NULL, 'DECOMPOSED', 'True', '[\"Mathlib\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO node_edges(task_id, parent_id, child_id)
         VALUES ('t-replan', 'n_outside', 'n_new_1')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    // Trying to drop externally shared `n_new_1` fails with Conflict.
    let ext_err = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "n_root",
            "keep_children": ["n_keep"],
            "shared_child_ids": ["n_ext_shared"],
            "child_specs": [{"node_id": "n_new_2", "statement": "True"}],
            "glue_proof": "exact n_keep"
        }),
        120.0,
    )
    .await;
    assert_eq!(ext_err["result"]["isError"], true, "{ext_err}");
    assert!(
        ext_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("shared by an active parent"),
        "{ext_err}"
    );

    // Keeping BOTH `n_keep` and externally shared `n_new_1` succeeds and adds `n_ext_shared` edge.
    let exec_ok = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "n_root",
            "keep_children": ["n_keep", "n_new_1"],
            "shared_child_ids": ["n_ext_shared"],
            "child_specs": [{"node_id": "n_new_2", "statement": "True"}],
            "glue_proof": "exact n_keep"
        }),
        125.0,
    )
    .await;
    assert_eq!(exec_ok["result"]["isError"], false, "{exec_ok}");
    let exec_body = decode_tool_json(&exec_ok);
    assert_eq!(exec_body["version"], 3);
    assert_eq!(exec_body["shared_child_ids"], json!(["n_ext_shared"]));
    let edge_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM node_edges WHERE parent_id = 'n_root' AND child_id = 'n_ext_shared')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert!(edge_exists);

    // 8. Bare `replan_node(action="execute")` supersedes pending proposals.
    let p3_resp = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "n_root",
            "keep_children": ["n_keep", "n_new_1"],
            "glue_proof": "exact n_keep",
            "rationale": "will be superseded by bare replan"
        }),
        130.0,
    )
    .await;
    assert_eq!(p3_resp["result"]["isError"], false, "{p3_resp}");
    let p3_id = decode_tool_json(&p3_resp)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    sqlx::query("DELETE FROM node_edges WHERE parent_id = 'n_outside'")
        .execute(pool.pool())
        .await
        .unwrap();
    let bare_resp = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({"action": "execute", "node_id": "n_root"}),
        135.0,
    )
    .await;
    assert_eq!(bare_resp["result"]["isError"], false, "{bare_resp}");
    let bare_body = decode_tool_json(&bare_resp);
    assert_eq!(bare_body["status"], "OPEN");
    assert_eq!(bare_body["version"], 4);
    let p3_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p3_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p3_status, "SUPERSEDED");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_audit_guards_dag_cycles_verified_staleness_deadlock_and_mock_backend() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };

    let repo = PgRepositories::new(pool.clone());
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, owner_planner, co_planners) VALUES
         ('t-dag', 'Demo.Dag', 'theorem root_g : True', '[\"Mathlib\"]', 'lean', 'MERGE_FAILED', 'PlanLead', '[]'),
         ('t-mock', 'Demo.Mock', 'theorem mock_g : True', '[\"Mathlib\"]', 'mock', 'ACTIVE', 'PlanLead', '[]'),
         ('t-arch', 'Demo.Arch', 'theorem arch_g : True', '[\"Mathlib\"]', 'lean', 'ARCHIVED', 'PlanLead', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports, depends_on, version, replan_count, min_tier, verified_body) VALUES
         ('t-dag', 'r_root', NULL, 'DECOMPOSED', 'theorem root_g : True', '[\"Mathlib\"]', '[]', 1, 0, 'A', NULL),
         ('t-dag', 'r_mid', 'r_root', 'DECOMPOSED', 'True', '[\"Mathlib\"]', '[]', 1, 0, 'A', NULL),
         ('t-dag', 'r_keep', 'r_mid', 'VERIFIED', 'True', '[\"Mathlib\"]', '[\"r_drop\"]', 1, 0, NULL, 'trivial'),
         ('t-dag', 'r_drop', 'r_mid', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL),
         ('t-dag', 'r_open', 'r_root', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 0, 'S', NULL),
         ('t-dag', 'r_maxed', 'r_root', 'OPEN', 'True', '[\"Mathlib\"]', '[]', 1, 5, NULL, NULL),
         ('t-dag', 'deep-1-a', 'r_root', 'VERIFIED', 'True', '[\"Mathlib\"]', '[]', 1, 0, NULL, 'trivial'),
         ('t-mock', 'm_root', NULL, 'OPEN', 'theorem mock_g : True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL),
         ('t-arch', 'a_root', NULL, 'OPEN', 'theorem arch_g : True', '[\"Mathlib\"]', '[]', 1, 0, NULL, NULL)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge.clone()),
    );
    let planner_svc = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge.clone());

    let prover_session = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });
    let planner_session = McpSession::from_auth(AuthContext {
        member_id: Some("PlanLead".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    });
    let planner_actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("PlanLead".into()),
    };

    // 1. Ancestor cycle via shared_child_ids (`r_mid` sharing its parent `r_root`) fails pre-Lean.
    let before = api.enqueue_count();
    let anc_cycle = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "r_mid",
            "shared_child_ids": ["r_root"],
            "glue_proof": "exact r_root"
        }),
        200.0,
    )
    .await;
    assert_eq!(anc_cycle["result"]["isError"], true, "{anc_cycle}");
    assert_eq!(
        api.enqueue_count(),
        before,
        "ancestor cycle must be rejected during preflight before Lean enqueue"
    );

    // 2. Mutual sibling depends_on cycle (`c1 <-> c2`) & parent cycle (`c1 -> r_open`) fail pre-Lean.
    for bad_specs in [
        json!([
            {"node_id": "c1", "statement": "True", "depends_on": ["c2"]},
            {"node_id": "c2", "statement": "True", "depends_on": ["c1"]}
        ]),
        json!([
            {"node_id": "c1", "statement": "True", "depends_on": ["r_open"]}
        ]),
    ] {
        let res = call_tool(
            &service,
            &prover_session,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "r_open",
                "child_specs": bad_specs,
                "glue_proof": "exact c1",
                "rationale": "cyclic specs"
            }),
            201.0,
        )
        .await;
        assert_eq!(res["result"]["isError"], true, "{res}");
    }
    assert_eq!(api.enqueue_count(), before);

    // 3. Dangling `depends_on` from kept child (`r_keep` depends on `r_drop`) blocks pruning `r_drop`.
    let dangling = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "r_mid",
            "keep_children": ["r_keep"],
            "glue_proof": "exact r_keep"
        }),
        202.0,
    )
    .await;
    assert_eq!(dangling["result"]["isError"], true, "{dangling}");
    assert_eq!(api.enqueue_count(), before);

    // 4. Lean binder sanitization collision (`deep-1-a` vs `deep_1_a`) fails cleanly.
    let collider = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "shared_child_ids": ["deep-1-a"],
            "child_specs": [{"node_id": "deep_1_a", "statement": "True"}],
            "glue_proof": "exact deep_1_a",
            "rationale": "binder collision"
        }),
        203.0,
    )
    .await;
    assert_eq!(collider["result"]["isError"], true, "{collider}");
    assert!(
        collider["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("binder collision"),
        "{collider}"
    );

    // 5. Security & input bounds: shared_child_ids > 8, prover planner_guidance, embedded secret,
    //    `helpers` typo, `replan_count >= 5`, `ARCHIVED` task, and `list` validation.
    let secret = format!("pmt_{}", "a".repeat(43));
    let secret_res = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_sec", "statement": "True"}],
            "glue_proof": format!("-- {secret}\nexact c_sec"),
            "rationale": "secret leak test"
        }),
        204.0,
    )
    .await;
    assert_eq!(secret_res["result"]["isError"], true, "{secret_res}");

    let guidance_res = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_g", "statement": "True", "planner_guidance": "inject"}],
            "glue_proof": "exact c_g",
            "rationale": "guidance injection"
        }),
        205.0,
    )
    .await;
    assert_eq!(guidance_res["error"]["code"], -32003, "{guidance_res}");

    let too_many_shared = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "shared_child_ids": ["s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9"],
            "glue_proof": "exact s1",
            "rationale": "too many shared"
        }),
        206.0,
    )
    .await;
    assert_eq!(
        too_many_shared["result"]["isError"], true,
        "{too_many_shared}"
    );

    let maxed = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_maxed",
            "child_specs": [{"node_id": "c_max", "statement": "True"}],
            "glue_proof": "exact c_max",
            "rationale": "at replan limit"
        }),
        207.0,
    )
    .await;
    assert_eq!(maxed["result"]["isError"], true, "{maxed}");

    let archived = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "a_root",
            "child_specs": [{"node_id": "c_arch", "statement": "True"}],
            "glue_proof": "exact c_arch",
            "rationale": "archived task"
        }),
        208.0,
    )
    .await;
    assert_eq!(archived["result"]["isError"], true, "{archived}");

    let bad_list = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-dag", "status": "BOGUS"}),
        209.0,
    )
    .await;
    assert_eq!(bad_list["result"]["isError"], true, "{bad_list}");

    let missing_list = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "no-such-task"}),
        210.0,
    )
    .await;
    assert_eq!(missing_list["result"]["isError"], true, "{missing_list}");

    // 6. Proposal targeting a node that subsequently became VERIFIED (same v1!)
    //    auto-supersedes and MUST NOT wipe out `verified_body`.
    let prop_ver = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_v1", "statement": "True"}],
            "glue_proof": "exact c_v1",
            "rationale": "proposed while OPEN"
        }),
        211.0,
    )
    .await;
    assert_eq!(prop_ver["result"]["isError"], false, "{prop_ver}");
    let pv_id = decode_tool_json(&prop_ver)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    sqlx::query(
        "UPDATE nodes SET status = 'VERIFIED', verified_body = 'trivial' WHERE node_id = 'r_open'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let enqueues_before_stale = api.enqueue_count();
    let stale_ver_err = planner_svc
        .approve_replan_proposal(&planner_actor, Some("t-dag"), &pv_id, "late", 212.0)
        .await;
    assert!(matches!(stale_ver_err, Err(DomainError::Conflict(_))));
    assert_eq!(api.enqueue_count(), enqueues_before_stale);
    let (node_st, body): (String, Option<String>) =
        sqlx::query_as("SELECT status, verified_body FROM nodes WHERE node_id = 'r_open'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(node_st, "VERIFIED");
    assert_eq!(body.as_deref(), Some("trivial"));
    let pv_st: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&pv_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(pv_st, "SUPERSEDED");

    // 7. Concurrent approve + reject never deadlocks (`40P01`) and exactly one wins.
    //    Also tests `parent.min_tier` inheritance ('S') on hard child & `MERGE_FAILED -> ACTIVE` reopen!
    sqlx::query("UPDATE nodes SET status = 'OPEN', verified_body = NULL WHERE node_id = 'r_open'")
        .execute(pool.pool())
        .await
        .unwrap();
    let prop_race = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "r_open",
            "child_specs": [{"node_id": "c_hard_inherit", "statement": "True", "difficulty": "hard"}],
            "glue_proof": "exact c_hard_inherit",
            "rationale": "race test"
        }),
        213.0,
    )
    .await;
    assert_eq!(prop_race["result"]["isError"], false, "{prop_race}");
    let race_id = decode_tool_json(&prop_race)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();

    let reject_input = pm_domain::RejectReplanProposalInput {
        proposal_id: race_id.clone(),
        review_note: "concurrent reject".into(),
        small_case: String::new(),
        counterexample: String::new(),
    };
    let (ap_res, rj_res) = tokio::join!(
        planner_svc.approve_replan_proposal(&planner_actor, Some("t-dag"), &race_id, "ok", 214.0),
        planner_svc.reject_replan_proposal_for_task(
            &planner_actor,
            Some("t-dag"),
            reject_input,
            214.0
        ),
    );
    match (&ap_res, &rj_res) {
        (Ok(_), Err(DomainError::Conflict(_))) => {
            let inherited: Option<String> =
                sqlx::query_scalar("SELECT min_tier FROM nodes WHERE node_id = 'c_hard_inherit'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(inherited.as_deref(), Some("S"));
            let task_st: String =
                sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = 't-dag'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(task_st, "ACTIVE");
        }
        (Err(DomainError::Conflict(_)), Ok(_)) => {
            // Re-run a clean approve on a fresh proposal to also verify inheritance + MERGE_FAILED -> ACTIVE.
            let p2 = call_tool(
                &service,
                &prover_session,
                "replan_node",
                json!({
                    "action": "propose",
                    "node_id": "r_open",
                    "child_specs": [{"node_id": "c_hard_inherit", "statement": "True", "difficulty": "hard"}],
                    "glue_proof": "exact c_hard_inherit",
                    "rationale": "post-race inherit test"
                }),
                215.0,
            )
            .await;
            let p2_id = decode_tool_json(&p2)["proposal_id"]
                .as_str()
                .unwrap()
                .to_string();
            planner_svc
                .approve_replan_proposal(&planner_actor, Some("t-dag"), &p2_id, "ok", 216.0)
                .await
                .unwrap();
            let inherited: Option<String> =
                sqlx::query_scalar("SELECT min_tier FROM nodes WHERE node_id = 'c_hard_inherit'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(inherited.as_deref(), Some("S"));
            let task_st: String =
                sqlx::query_scalar("SELECT status FROM tasks WHERE task_id = 't-dag'")
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
            assert_eq!(task_st, "ACTIVE");
        }
        other => panic!("expected exactly one winner without deadlock, got: {other:?}"),
    }

    // 8. `mock` backend replan succeeds without external Lean enqueue while validating imports.
    let enqueues_before_mock = api.enqueue_count();
    let bad_mock_import = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "m_root",
            "child_specs": [{"node_id": "m_c1", "statement": "True", "imports": ["Forbidden.Mod"]}],
            "glue_proof": "exact m_c1",
            "rationale": "mock bad import"
        }),
        220.0,
    )
    .await;
    assert_eq!(
        bad_mock_import["result"]["isError"], true,
        "{bad_mock_import}"
    );

    let mock_ok = call_tool(
        &service,
        &planner_session,
        "replan_node",
        json!({
            "action": "execute",
            "node_id": "m_root",
            "child_specs": [{"node_id": "m_c1", "statement": "True", "depends_on": []}],
            "glue_proof": "exact m_c1"
        }),
        221.0,
    )
    .await;
    assert_eq!(mock_ok["result"]["isError"], false, "{mock_ok}");
    assert_eq!(
        api.enqueue_count(),
        enqueues_before_mock,
        "mock backend must not enqueue external Lean jobs"
    );

    // 9. Legacy v3 replan_proposals rows (missing optional fields, `id`/`title`
    //    aliases, structured object `hypothesis_changes`, double-encoded JSON
    //    strings, and bare statement strings) must list/reject cleanly, fail fast
    //    on approval when node_id is missing/invalid, and approve cleanly when valid.
    let m_ver: i32 = sqlx::query_scalar("SELECT version FROM nodes WHERE node_id = 'm_root'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO replan_proposals(
             proposal_id, task_id, target_node_id, proposer_member,
             status, keep_children, shared_child_ids, child_specs,
             glue_proof, glue_helpers, rationale, target_version, created_at
         ) VALUES
         (
             'rp_legacy_bare', 't-mock', 'm_root', 'Ada',
             'PENDING', '[]', '[]',
             '[\"True\", {\"title\":\"q0 = 6257\",\"statement\":\"True\"}]',
             'trivial', '', 'legacy bare string spec', $1, 222.0
         ),
         (
             'rp_legacy_minimal', 't-mock', 'm_root', 'Ada',
             'PENDING', '[]', '[]',
             '[{\"id\":\"m_legacy_1\",\"statement\":\"True\",\"min_tier\":null,\"hypothesis_changes\":[{\"kind\":\"weakened\",\"before\":\"old\",\"after\":\"new\"}]}, \"{\\\"node_id\\\":\\\"m_legacy_2\\\",\\\"statement\\\":\\\"True\\\"}\"]',
             'exact m_legacy_1', '', 'legacy minimal object spec', $1, 223.0
         )",
    )
    .bind(m_ver)
    .execute(pool.pool())
    .await
    .unwrap();

    let listed_legacy = planner_svc
        .list_replan_proposals("t-mock", Some("PENDING"))
        .await
        .expect("listing legacy proposals must not fail");
    assert_eq!(listed_legacy.len(), 2);

    let mcp_listed_legacy = call_tool(
        &service,
        &prover_session,
        "replan_node",
        json!({"action": "list", "task_id": "t-mock", "status": "PENDING"}),
        223.5,
    )
    .await;
    assert_eq!(
        mcp_listed_legacy["result"]["isError"], false,
        "{mcp_listed_legacy}"
    );

    let enqueues_before_legacy = api.enqueue_count();
    let bad_legacy_approve = planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-mock"),
            "rp_legacy_bare",
            "reject invalid legacy ids",
            224.0,
        )
        .await;
    assert!(
        matches!(bad_legacy_approve, Err(DomainError::BadRequest(_))),
        "expected BadRequest for bare-string legacy proposal, got {bad_legacy_approve:?}"
    );
    assert_eq!(
        api.enqueue_count(),
        enqueues_before_legacy,
        "invalid legacy proposal must fail fast before verifier dispatch"
    );

    planner_svc
        .reject_replan_proposal_for_task(
            &planner_actor,
            Some("t-mock"),
            pm_domain::RejectReplanProposalInput {
                proposal_id: "rp_legacy_bare".into(),
                review_note: "superseded legacy format".into(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            224.5,
        )
        .await
        .expect("direct planner rejection");
    let bare_status: String = sqlx::query_scalar(
        "SELECT status FROM replan_proposals WHERE proposal_id = 'rp_legacy_bare'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(bare_status, "REJECTED");

    planner_svc
        .approve_replan_proposal(
            &planner_actor,
            Some("t-mock"),
            "rp_legacy_minimal",
            "approve legacy minimal",
            225.0,
        )
        .await
        .expect("legacy minimal proposal with valid node_ids should approve");
    let legacy_nodes: Vec<(String, String)> = sqlx::query_as(
        "SELECT node_id, difficulty FROM nodes
         WHERE node_id IN ('m_legacy_1', 'm_legacy_2')
         ORDER BY node_id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        legacy_nodes,
        vec![
            ("m_legacy_1".to_string(), "normal".to_string()),
            ("m_legacy_2".to_string(), "normal".to_string()),
        ]
    );

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn proposal_dedup_caps_and_stale_reclaim_bound_backlog() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t-cap','Demo.Cap','True','[]','lean','Lead');
           INSERT INTO nodes(task_id,node_id,version,status,statement,imports)
           VALUES ('t-cap','n1',1,'NEEDS_REPLAN','True','[]'),
                  ('t-cap','n2',1,'VERIFIED','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let mut cfg = McpConfig::default()
        .with_planner_tools(planner_tools)
        .with_external_verifier(bridge);
    cfg.native_decomposition = true;
    let service = McpService::new(repo.clone(), cfg);
    let prover_for = |member: &str| {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".to_string()]),
            ..Default::default()
        })
    };
    let propose = |member: &str, suffix: &str, now: f64| {
        let sess = prover_for(member);
        let svc = &service;
        let suffix = suffix.to_string();
        async move {
            call_tool(
                svc,
                &sess,
                "replan_node",
                json!({
                    "action": "propose",
                    "node_id": "n1",
                    "child_specs": [{"node_id": format!("c_{suffix}"), "statement": "True"}],
                    "glue_proof": format!("exact c_{suffix}"),
                    "rationale": format!("refine {suffix}")
                }),
                now,
            )
            .await
        }
    };

    // Same proposer submitting twice supersedes their prior PENDING proposal.
    let first = propose("alice", "1", 100.0).await;
    assert_eq!(first["result"]["isError"], false, "{first}");
    let p1 = decode_tool_json(&first)["proposal_id"]
        .as_str()
        .unwrap()
        .to_string();
    let second = propose("alice", "2", 101.0).await;
    assert_eq!(second["result"]["isError"], false, "{second}");
    let p1_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = $1")
            .bind(&p1)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(p1_status, "SUPERSEDED");

    // 4 more distinct proposers reach the per-node cap of 5; the 6th is rejected.
    for (idx, who) in [(3, "bob"), (4, "carol"), (5, "dave"), (6, "erin")] {
        let res = propose(who, &idx.to_string(), 100.0 + idx as f64).await;
        assert_eq!(res["result"]["isError"], false, "{res}");
    }
    let sixth = propose("frank", "7", 110.0).await;
    assert_eq!(sixth["result"]["isError"], true, "{sixth}");
    assert!(
        sixth["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("limit 5"),
        "{sixth}"
    );

    // Stale PENDING proposal targeting an already VERIFIED node is superseded by reclaim.
    sqlx::query(
        "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,target_version,proposer_member,proposer_tier,keep_children,child_specs,glue_proof,glue_helpers,rationale,status,created_at)
         VALUES ('rp_stale','t-cap','n2',1,'zoe','A','[]','[]','trivial','','old','PENDING',10.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pm_data::LeaseReclaimer::reclaim_if_leader(&repo, 200.0)
        .await
        .unwrap();
    let stale_status: String =
        sqlx::query_scalar("SELECT status FROM replan_proposals WHERE proposal_id = 'rp_stale'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(stale_status, "SUPERSEDED");

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn concurrent_proposals_respect_per_node_cap_and_same_proposer_dedup() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t-race','Demo.Race','True','[]','lean','Lead');
           INSERT INTO nodes(task_id,node_id,version,status,statement,imports)
           VALUES ('t-race','n_cap',1,'NEEDS_REPLAN','True','[]'),
                  ('t-race','n_same',1,'NEEDS_REPLAN','True','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let service = Arc::new(McpService::new(
        repo.clone(),
        McpConfig::default()
            .with_planner_tools(planner_tools)
            .with_external_verifier(bridge),
    ));

    let make_session = |member: &str| {
        McpSession::from_auth(AuthContext {
            member_id: Some(member.into()),
            primary_role: Some("prover".into()),
            roles: BTreeSet::from(["prover".to_string()]),
            ..Default::default()
        })
    };

    // Seed 4 pending proposals on `n_cap` (limit is 5).
    for (idx, member) in [(1, "m1"), (2, "m2"), (3, "m3"), (4, "m4")] {
        let sess = make_session(member);
        let resp = call_tool(
            &service,
            &sess,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": format!("c_seed_{idx}"), "statement": "True"}],
                "glue_proof": format!("exact c_seed_{idx}"),
                "rationale": "seed"
            }),
            100.0 + idx as f64,
        )
        .await;
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    // Two distinct proposers race for the 5th and final slot concurrently.
    let s5 = make_session("m5");
    let s6 = make_session("m6");
    let svc_a = service.clone();
    let svc_b = service.clone();
    let (r5, r6) = tokio::join!(
        call_tool(
            &svc_a,
            &s5,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": "c_race_5", "statement": "True"}],
                "glue_proof": "exact c_race_5",
                "rationale": "race 5"
            }),
            110.0,
        ),
        call_tool(
            &svc_b,
            &s6,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_cap",
                "child_specs": [{"node_id": "c_race_6", "statement": "True"}],
                "glue_proof": "exact c_race_6",
                "rationale": "race 6"
            }),
            110.0,
        )
    );
    let ok_count = [r5, r6]
        .iter()
        .filter(|r| r["result"]["isError"] == false)
        .count();
    assert_eq!(
        ok_count, 1,
        "exactly one concurrent 5th proposal must succeed"
    );
    let cap_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM replan_proposals WHERE target_node_id = 'n_cap' AND status = 'PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(cap_pending, 5);

    // Two concurrent proposals from the same proposer on `n_same` must leave strictly 1 PENDING.
    let sa1 = make_session("alice");
    let sa2 = make_session("alice");
    let svc_c = service.clone();
    let svc_d = service.clone();
    let (ra1, ra2) = tokio::join!(
        call_tool(
            &svc_c,
            &sa1,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_same",
                "child_specs": [{"node_id": "c_alice_1", "statement": "True"}],
                "glue_proof": "exact c_alice_1",
                "rationale": "rev 1"
            }),
            120.0,
        ),
        call_tool(
            &svc_d,
            &sa2,
            "replan_node",
            json!({
                "action": "propose",
                "node_id": "n_same",
                "child_specs": [{"node_id": "c_alice_2", "statement": "True"}],
                "glue_proof": "exact c_alice_2",
                "rationale": "rev 2"
            }),
            120.0,
        )
    );
    assert_eq!(ra1["result"]["isError"], false, "{ra1}");
    assert_eq!(ra2["result"]["isError"], false, "{ra2}");
    let same_pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM replan_proposals WHERE target_node_id = 'n_same' AND status = 'PENDING'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(same_pending, 1);

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn glue_decomposition_and_replan_enforce_2mib_limit_and_deduct_pruned_nodes() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let repo = PgRepositories::new(pool.clone());
    let big_body = format!("by\n  -- {}\n  trivial", "a".repeat(1_900_000));
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
         VALUES ('t-size','Demo.Size','True','[]','lean','Lead'),
                ('t-shrink','Demo.Shrink','True','[]','lean','Lead')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,version,status,statement,imports,verified_body,claimed_by,lease_expires_at,lease_epoch)
         VALUES ('t-size','sz_root',NULL,1,'DECOMPOSED','True','[]',NULL,NULL,NULL,0),
                ('t-size','sz_big','sz_root',1,'VERIFIED','True','[]',$1,NULL,NULL,0),
                ('t-size','sz_leaf','sz_root',1,'LEASED','1 + 1 = 2','[]',NULL,'Ada:1',500.0,1),
                ('t-shrink','sh_root',NULL,1,'DECOMPOSED','True','[]',NULL,NULL,NULL,0),
                ('t-shrink','sh_old_big','sh_root',1,'VERIFIED','True','[]',$1,NULL,NULL,0)",
    )
    .bind(&big_body)
    .execute(pool.pool())
    .await
    .unwrap();

    let api = Arc::new(MockTrustedApi::passing());
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let planner_tools = Arc::new(
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone()),
    );
    let mut cfg = McpConfig::default()
        .with_planner_tools(planner_tools)
        .with_external_verifier(bridge);
    cfg.native_decomposition = true;
    let service = McpService::new(repo.clone(), cfg);
    let prover = McpSession::from_auth(AuthContext {
        member_id: Some("Ada".into()),
        primary_role: Some("prover".into()),
        roles: BTreeSet::from(["prover".to_string()]),
        ..Default::default()
    });

    let heavy_glue = format!("by\n  -- {}\n  exact c_over", "b".repeat(250_000));
    let oversized_single_node_glue =
        format!("by\n  -- {}\n  exact c_over", "b".repeat(2 * 1024 * 1024));
    let before_enqueues = api.enqueue_count();

    // 1. Single-node decomposition glue exceeding 2 MiB is still rejected before enqueueing.
    let decomp_node_over = call_tool(
        &service,
        &prover,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "sz_leaf",
            "agent_id": "Ada:1",
            "lease_epoch": 1,
            "submission_id": "sub_decomp_node_over",
            "child_specs": [
                {"node_id": "c_over", "statement": "0 + 2 = 2"},
                {"node_id": "c_over_2", "statement": "2 = 2"}
            ],
            "glue_proof": oversized_single_node_glue
        }),
        99.0,
    )
    .await;
    assert_eq!(
        decomp_node_over["result"]["isError"], true,
        "{decomp_node_over}"
    );
    let err_text = decomp_node_over["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        err_text.contains("2097152") || err_text.contains("2 MiB"),
        "{decomp_node_over}"
    );
    assert_eq!(
        api.enqueue_count(),
        before_enqueues,
        "oversized single-node glue must never enqueue to external verifier"
    );

    // 2. A replan must include the surviving sz_big in its projection.
    let heavy_replan_glue = format!("by\n  -- {}\n  exact c_over_replan", "b".repeat(250_000));
    let rejected = call_tool(
        &service,
        &prover,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "sz_leaf",
            "child_specs": [{"node_id": "c_over_replan", "statement": "True"}],
            "glue_proof": heavy_replan_glue,
            "rationale": "multi-file task replan"
        }),
        100.0,
    )
    .await;
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    let error = decode_tool_json(&rejected);
    assert_eq!(error["error_code"], "REPLAN_SOURCE_BUDGET_EXCEEDED");
    assert!(error["current_bytes"].as_u64().unwrap() < 2_097_152);
    assert!(error["projected_bytes"].as_u64().unwrap() > 2_097_152);
    assert_eq!(api.enqueue_count(), before_enqueues);

    // 3. Decomposition glue pushing whole task above 2 MiB (while the node itself
    //    is <= 2 MiB) is now accepted because oversized tasks auto-promote to
    //    multi-file Lake verification at merge time.
    let decomp_ok = call_tool(
        &service,
        &prover,
        "decompose_node",
        json!({
            "mode": "refinement",
            "node_id": "sz_leaf",
            "agent_id": "Ada:1",
            "lease_epoch": 1,
            "submission_id": "sub_decomp_over",
            "child_specs": [
                {"node_id": "c_over", "statement": "0 + 2 = 2"},
                {"node_id": "c_over_2", "statement": "2 = 2"}
            ],
            "glue_proof": heavy_glue
        }),
        101.0,
    )
    .await;
    assert_eq!(decomp_ok["result"]["isError"], false, "{decomp_ok}");
    let after_decomp = api.enqueue_count();
    assert!(
        after_decomp > before_enqueues,
        "decomposition above whole-task 2 MiB must enqueue to verifier"
    );

    // 4. Replan pruning the 1.9 MiB child (`sh_old_big`) also succeeds.
    let padded_shrink_glue = format!("by\n  -- {}\n  exact sh_small", "c".repeat(250_000));
    let shrink_ok = call_tool(
        &service,
        &prover,
        "replan_node",
        json!({
            "action": "propose",
            "node_id": "sh_root",
            "keep_children": [],
            "child_specs": [{"node_id": "sh_small", "statement": "True"}],
            "glue_proof": padded_shrink_glue,
            "rationale": "replace oversized child with compact split"
        }),
        102.0,
    )
    .await;
    assert_eq!(shrink_ok["result"]["isError"], false, "{shrink_ok}");
    assert_eq!(api.enqueue_count(), after_decomp + 1);

    pool.close().await;
    cleanup.finish().await;
}
