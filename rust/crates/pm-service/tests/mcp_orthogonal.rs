//! End-to-end PostgreSQL 16 integration tests for the 15 canonical orthogonal MCP tools,
//! strict RBAC parity across roles, and 1-release legacy alias compatibility (#876 / #975).

mod mcp_common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mcp_common::{NegativeCacheSeed, NodeSeed, PgMcpFixture, TaskSeed};
use pm_data::{
    DataError, McpProverRepository, McpReadRepository, NodeWriteRepository, PgRepositories,
};
use pm_domain::{
    ClaimNextNodeRequest, ClaimNodeRequest, ClaimedNodeLease, CommitDecompositionOutcome,
    CommitDecompositionRequest, CommitVerifiedProofOutcome, CommitVerifiedProofRequest,
    DomainError, EnqueueVerificationJobRequest, FailureHistoryPage, LeaseStatusRecord,
    ListFailureHistoryQuery, ListNotesQuery, LockedNodeSnapshot, MemberLeaseItem, OpenNodeItem,
    PostNoteRequest, PublicVerificationJobRecord, RenewLeaseRequest, ReportFailureOutcome,
    ReportFailureRequest, ReportPresenceRequest, SaveCheckpointOutcome, SaveCheckpointRequest,
    SearchVerifiedLemmasQuery, SubmissionReceiptKey, SubmissionReceiptOutcome, TaskNoteRecord,
    TaskOverviewBundle, TaskScopeRecord, VerificationJobOwner, VerifiedLemmaRecord,
};
use pm_service::{
    auth::{AuthContext, VERIFIER_ROLES},
    mcp::{
        planner_tools::PlannerToolsBackend, signatures::SignatureIndex, toolkit::ToolkitCatalog,
        McpConfig, McpOutcome, McpService, McpSession,
    },
};
use serde_json::{json, Value};

#[derive(Clone)]
struct RecordingRepo {
    inner: PgRepositories,
    prover_calls: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl RecordingRepo {
    fn new(inner: PgRepositories) -> Self {
        Self {
            inner,
            prover_calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl McpReadRepository for RecordingRepo {
    async fn list_failure_history(
        &self,
        query: &ListFailureHistoryQuery,
        now: f64,
    ) -> Result<FailureHistoryPage, DataError> {
        self.inner.list_failure_history(query, now).await
    }

    async fn get_task_scope(&self, task_id: &str) -> Result<Option<TaskScopeRecord>, DataError> {
        self.inner.get_task_scope(task_id).await
    }

    async fn get_task_overview_bundle(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Option<TaskOverviewBundle>, DataError> {
        self.inner.get_task_overview_bundle(task_id, now).await
    }

    async fn search_verified_lemmas(
        &self,
        query: &SearchVerifiedLemmasQuery,
    ) -> Result<Vec<VerifiedLemmaRecord>, DataError> {
        self.inner.search_verified_lemmas(query).await
    }
}

#[async_trait]
impl NodeWriteRepository for RecordingRepo {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
        self.inner.claim_node(req).await
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        self.inner.claim_next_node(req).await
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        self.inner.renew_lease(req).await
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        self.inner.get_lease_status(node_id, agent_id, now).await
    }

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        self.inner.list_open_nodes(task_id, now).await
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        self.inner.list_active_leases(member_key, now).await
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        self.inner.save_checkpoint(req).await
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        self.inner.report_failure(req).await
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        self.inner
            .record_or_replay_submission_receipt(key, request_digest, result_json)
            .await
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        self.inner.post_note(req).await
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        self.inner.list_notes(query).await
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        self.inner.report_presence(req).await
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        self.inner.lock_nodes_ascending(node_ids).await
    }

    async fn enqueue_verification_job(
        &self,
        req: &EnqueueVerificationJobRequest,
    ) -> Result<PublicVerificationJobRecord, DataError> {
        self.inner.enqueue_verification_job(req).await
    }

    async fn verification_job_owners(
        &self,
        ids: &[String],
    ) -> Result<Vec<VerificationJobOwner>, DataError> {
        self.inner.verification_job_owners(ids).await
    }

    async fn get_verification_job(
        &self,
        job_id: &str,
        now: f64,
    ) -> Result<Option<PublicVerificationJobRecord>, DataError> {
        self.inner.get_verification_job(job_id, now).await
    }

    async fn commit_verified_proof(
        &self,
        req: &CommitVerifiedProofRequest,
    ) -> Result<CommitVerifiedProofOutcome, DataError> {
        self.inner.commit_verified_proof(req).await
    }

    async fn commit_decomposition(
        &self,
        req: &CommitDecompositionRequest,
    ) -> Result<CommitDecompositionOutcome, DataError> {
        self.inner.commit_decomposition(req).await
    }
}

#[async_trait]
impl McpProverRepository for RecordingRepo {
    async fn prover_notice_call(
        &self,
        operation: &str,
        actor: &str,
        args: &Value,
        _now: f64,
    ) -> Result<Value, DataError> {
        self.prover_calls
            .lock()
            .unwrap()
            .push((operation.into(), actor.into(), args.clone()));
        Ok(json!({"operation": operation, "actor": actor, "args": args}))
    }

    async fn prover_replan_call(
        &self,
        operation: &str,
        actor: &str,
        args: &Value,
        _now: f64,
    ) -> Result<Value, DataError> {
        self.prover_calls
            .lock()
            .unwrap()
            .push((operation.into(), actor.into(), args.clone()));
        Ok(json!({"operation": operation, "actor": actor, "args": args}))
    }
}

#[derive(Default)]
struct RecordingPlannerBackend;

#[async_trait]
impl PlannerToolsBackend for RecordingPlannerBackend {
    async fn call(
        &self,
        _session: &McpSession,
        tool: &str,
        args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({"tool": tool, "args": args}))
    }
}

fn session(member: &str, role: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.to_string()]),
        ..Default::default()
    })
}

fn instance_session(member: &str, role: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(member.into()),
        agent_id: Some(format!("{member}:slot-1")),
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.to_string()]),
        instance_enabled: Some(true),
        ..Default::default()
    })
}

async fn call_raw(
    svc: &McpService<RecordingRepo>,
    caller: &McpSession,
    name: &str,
    args: Value,
) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": args},
    });
    match svc.dispatch(caller, &req, 1_000.0).await {
        McpOutcome::Reply(v) => v,
        other => panic!("expected reply, got {other:?}"),
    }
}

async fn call_ok(
    svc: &McpService<RecordingRepo>,
    caller: &McpSession,
    name: &str,
    args: Value,
) -> Value {
    let reply = call_raw(svc, caller, name, args).await;
    assert!(
        reply.get("error").is_none(),
        "unexpected rpc error: {reply}"
    );
    assert_eq!(reply["result"]["isError"], false, "tool error: {reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

async fn call_bad(
    svc: &McpService<RecordingRepo>,
    caller: &McpSession,
    name: &str,
    args: Value,
    ctx: &str,
) {
    let reply = call_raw(svc, caller, name, args).await;
    assert!(
        reply.get("error").is_none(),
        "{ctx}: expected tool BadRequest, got rpc error {reply}"
    );
    assert_eq!(reply["result"]["isError"], true, "{ctx}: {reply}");
}

fn make_service(repo: RecordingRepo, native_decomposition: bool) -> McpService<RecordingRepo> {
    let sig_index = Arc::new(
        SignatureIndex::from_json_str(
            &json!({
                "revision": "rev-orth",
                "modules": {
                    "Custom.Allowed": [
                        {"name": "demo_lemma", "type": "True"}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap(),
    );
    let toolkit = Arc::new(
        ToolkitCatalog::from_json_str(
            &json!({
                "schema_version": 1,
                "revision": "0123456789abcdef0123456789abcdef01234567",
                "source_repo": "https://github.com/ProofMesh-org/ProofMesh",
                "lean_toolchain": "leanprover/lean4:v4.14.0",
                "mathlib_rev": null,
                "entries": [
                    {
                        "id": "demo-kit",
                        "kind": "kit",
                        "stage": "sieve",
                        "summary": "Demo orthogonal kit",
                        "import": "Custom.Allowed"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap(),
    );
    let config = McpConfig {
        native_decomposition,
        ..McpConfig::default()
    }
    .with_signature_index(sig_index)
    .with_toolkit_catalog(toolkit)
    .with_planner_tools(Arc::new(RecordingPlannerBackend));
    McpService::new(repo, config)
}

async fn build_fixture(
    native_decomposition: bool,
) -> Option<(PgMcpFixture, RecordingRepo, McpService<RecordingRepo>)> {
    let fx = PgMcpFixture::new().await?;
    fx.seed_task(TaskSeed {
        task_id: "t1".into(),
        module_name: "Task.Demo".into(),
        status: "ACTIVE".into(),
        allowed_imports: vec!["Custom.Allowed".into()],
        dispatch_enabled: true,
        priority: 50,
        tags: vec!["tool-kit".into()],
        ..Default::default()
    })
    .await;
    for (id, status) in [
        ("n_direct", "OPEN"),
        ("n_auto", "OPEN"),
        ("n_skel", "OPEN"),
        ("n_refine", "OPEN"),
        ("n_shared", "OPEN"),
        ("n_verified", "VERIFIED"),
    ] {
        fx.seed_node(NodeSeed {
            node_id: id.into(),
            task_id: "t1".into(),
            version: 1,
            status: status.into(),
            statement: format!("theorem {id}_goal : True"),
            verified_body: (status == "VERIFIED").then(|| "by trivial".into()),
            ..Default::default()
        })
        .await;
    }
    fx.seed_negative_cache(NegativeCacheSeed {
        node_id: "n_direct".into(),
        version: 1,
        failure_class: "LOCAL_STUCK".into(),
        strategy_fingerprint: "fp1".into(),
        tried_approach: "simp".into(),
        ..Default::default()
    })
    .await;
    let repo = RecordingRepo::new(fx.repo.clone());
    let svc = make_service(repo.clone(), native_decomposition);
    Some((fx, repo, svc))
}

#[tokio::test]
async fn all_15_orthogonal_tools_route_every_mode_view_scope_and_action() {
    let Some((fx, repo, svc)) = build_fixture(true).await else {
        return;
    };
    let prover = session("ada", "prover");
    let planner = session("lead", "planner");

    // 1. claim_node: specific node_id vs omitted node_id (auto-claim).
    let args = json!({"node_id": "n_direct", "agent_id": "ada:1"});
    let direct = call_ok(&svc, &prover, "claim_node", args).await;
    assert_eq!(direct["node_id"], "n_direct");
    let args = json!({"task_ids": ["t1"], "agent_id": "ada:1"});
    let auto = call_ok(&svc, &prover, "claim_node", args).await;
    assert_eq!(auto["node_id"], "n_auto");
    assert_eq!(auto["dispatched"], true);
    let bad = json!({"force_takeover": true});
    call_bad(&svc, &planner, "claim_node", bad, "force_takeover").await;

    // 2. manage_lease: renew, status, list + invalid/missing action.
    let args = json!({"action": "renew", "node_id": "n_direct", "agent_id": "ada:1"});
    let renewed = call_ok(&svc, &prover, "manage_lease", args).await;
    assert_eq!(renewed["node_id"], "n_direct");
    let args = json!({"action": "status", "node_id": "n_direct"});
    let status = call_ok(&svc, &prover, "manage_lease", args).await;
    assert_eq!(status["node_id"], "n_direct");
    let active = call_ok(&svc, &prover, "manage_lease", json!({"action": "list"})).await;
    assert_eq!(active["member_id"], "ada");
    assert!(active["leases"].as_array().unwrap().len() >= 2);
    for bad in [json!({}), json!({"action": "bogus"})] {
        call_bad(&svc, &prover, "manage_lease", bad, "manage_lease").await;
    }

    // 3 & 4. submit_proof (draft, final, default) + get_verification_job.
    let args = json!({
        "mode": "draft",
        "node_id": "n_direct",
        "agent_id": "ada:1",
        "proof_body": "by trivial"
    });
    let draft = call_ok(&svc, &prover, "submit_proof", args).await;
    assert_eq!(draft["operation"], "verify_draft");
    let args = json!({"job_id": draft["job_id"]});
    let draft_job = call_ok(&svc, &prover, "get_verification_job", args).await;
    assert_eq!(draft_job["operation"], "verify_draft");
    let bad_draft_tokens = json!({
        "mode": "draft",
        "node_id": "n_direct",
        "agent_id": "ada:1",
        "proof_body": "by trivial",
        "tokens_used": 10
    });
    call_bad(&svc, &prover, "submit_proof", bad_draft_tokens, "draft").await;
    let args = json!({
        "mode": "final",
        "node_id": "n_direct",
        "agent_id": "ada:1",
        "proof_body": "by trivial",
        "tokens_used": 10
    });
    let final_explicit = call_ok(&svc, &prover, "submit_proof", args).await;
    assert_eq!(final_explicit["operation"], "submit_proof");
    let args = json!({
        "node_id": "n_auto",
        "agent_id": "ada:1",
        "proof_body": "by trivial"
    });
    let final_default = call_ok(&svc, &prover, "submit_proof", args).await;
    assert_eq!(final_default["operation"], "submit_proof");
    let bad_mode = json!({"mode": "bogus", "node_id": "n_direct", "proof_body": "by trivial"});
    call_bad(&svc, &prover, "submit_proof", bad_mode, "submit_proof").await;

    // 5. decompose_node: skeleton (with legacy replay parity) + refinement.
    let args = json!({"node_id": "n_skel", "agent_id": "ada:1"});
    let skel_lease = call_ok(&svc, &prover, "claim_node", args).await;
    let skel_args = json!({
        "mode": "skeleton",
        "node_id": "n_skel",
        "agent_id": "ada:1",
        "lease_epoch": skel_lease["lease_epoch"],
        "submission_id": "orth-skel-1",
        "skeleton_proof": "by\n  have h1 : True := by sorry\n  exact h1"
    });
    let skel_out = call_ok(&svc, &prover, "decompose_node", skel_args).await;
    assert_eq!(skel_out["status"], "DECOMPOSED");
    assert_eq!(skel_out["replayed"], false);
    let replay_args = json!({
        "node_id": "n_skel",
        "agent_id": "ada:1",
        "lease_epoch": skel_lease["lease_epoch"],
        "submission_id": "orth-skel-1",
        "skeleton_proof": "by\n  have h1 : True := by sorry\n  exact h1"
    });
    let legacy_replay = call_ok(&svc, &prover, "submit_skeleton", replay_args).await;
    assert_eq!(legacy_replay["replayed"], true);

    let args = json!({"node_id": "n_refine", "agent_id": "ada:1"});
    let ref_lease = call_ok(&svc, &prover, "claim_node", args).await;
    let ref_args = json!({
        "mode": "refinement",
        "node_id": "n_refine",
        "agent_id": "ada:1",
        "lease_epoch": ref_lease["lease_epoch"],
        "submission_id": "orth-ref-1",
        "glue_proof": "by exact c_orth",
        "child_specs": [{"node_id": "c_orth", "statement": "True"}],
        "shared_child_ids": ["n_shared"]
    });
    let ref_out = call_ok(&svc, &prover, "decompose_node", ref_args).await;
    assert_eq!(ref_out["status"], "DECOMPOSED");
    for bad in [
        json!({"node_id": "n_direct"}),
        json!({"mode": "bogus", "node_id": "n_direct"}),
    ] {
        call_bad(&svc, &prover, "decompose_node", bad, "decompose_node").await;
    }

    // native_decomposition=false gate is preserved on decompose_node.
    let svc_no_decomp = make_service(repo.clone(), false);
    let gated_args = json!({
        "mode": "skeleton",
        "node_id": "n_skel",
        "skeleton_proof": "by sorry",
        "lease_epoch": 1,
        "submission_id": "s1"
    });
    let unavail = call_raw(&svc_no_decomp, &prover, "decompose_node", gated_args).await;
    assert_eq!(unavail["result"]["isError"], true);
    let unavail_text = unavail["result"]["content"][0]["text"].as_str().unwrap();
    assert!(unavail_text.contains("native decomposition"));

    // 6 & 7. save_checkpoint + report_failure.
    let args = json!({"node_id": "n_direct", "agent_id": "ada:1", "partial_code": "by trivial"});
    let ckpt = call_ok(&svc, &prover, "save_checkpoint", args).await;
    assert_eq!(ckpt["node_id"], "n_direct");
    let args = json!({
        "node_id": "n_direct",
        "agent_id": "ada:1",
        "failure_class": "LOCAL_STUCK",
        "release": true
    });
    let fail = call_ok(&svc, &prover, "report_failure", args).await;
    assert_eq!(fail["status"], "OPEN");

    // 8. search_knowledge: signatures, imports, toolkit, lemmas + bad scope.
    let args = json!({"scope": "signatures", "task_id": "t1"});
    let sigs = call_ok(&svc, &prover, "search_knowledge", args).await;
    assert_eq!(sigs["signatures"][0]["name"], "demo_lemma");
    let args = json!({"scope": "imports", "task_id": "t1", "query": "demo_lemma"});
    let imp = call_ok(&svc, &prover, "search_knowledge", args).await;
    assert_eq!(imp["signatures"][0]["name"], "demo_lemma");
    let args = json!({"scope": "toolkit", "query": "demo"});
    let tk = call_ok(&svc, &prover, "search_knowledge", args).await;
    assert_eq!(tk["entries"][0]["id"], "demo-kit");
    let args = json!({"scope": "lemmas", "query": "n_verified"});
    let lemmas = call_ok(&svc, &prover, "search_knowledge", args).await;
    assert_eq!(lemmas["results"][0]["node_id"], "n_verified");
    for bad in [json!({}), json!({"scope": "bogus", "query": "x"})] {
        call_bad(&svc, &prover, "search_knowledge", bad, "search_knowledge").await;
    }

    // 9. list_work: open_nodes, tasks, dispatch_queue (with required_tags).
    let args = json!({"view": "open_nodes", "task_id": "t1"});
    let open = call_ok(&svc, &prover, "list_work", args).await;
    assert_eq!(open["task_id"], "t1");
    let args = json!({"view": "tasks", "ready_only": true});
    let tasks = call_ok(&svc, &planner, "list_work", args).await;
    assert_eq!(tasks["tool"], "list_tasks");
    assert!(tasks["args"].get("view").is_none());
    let args = json!({
        "view": "dispatch_queue",
        "limit": 10,
        "ready_only": true,
        "required_tags": ["tool-kit"]
    });
    let queue = call_ok(&svc, &planner, "list_work", args).await;
    assert_eq!(queue["tool"], "get_dispatch_queue");
    assert!(queue["args"].get("view").is_none());
    assert_eq!(queue["args"]["required_tags"], json!(["tool-kit"]));
    for bad in [json!({}), json!({"view": "bogus"})] {
        call_bad(&svc, &planner, "list_work", bad, "list_work").await;
    }

    // 10. inspect_task: summary, overview, merged, failures (proves view stripped).
    let args = json!({"view": "summary", "task_id": "t1"});
    let summary = call_ok(&svc, &planner, "inspect_task", args).await;
    assert_eq!(summary["tool"], "get_task_summary");
    assert!(summary["args"].get("view").is_none());
    let args = json!({"view": "overview", "task_id": "t1"});
    let overview = call_ok(&svc, &planner, "inspect_task", args).await;
    assert_eq!(overview["task_id"], "t1");
    let args = json!({"view": "merged", "task_id": "t1"});
    let merged = call_ok(&svc, &planner, "inspect_task", args).await;
    assert_eq!(merged["tool"], "get_merged_proof");
    let args = json!({"view": "failures", "task_id": "t1"});
    let failures = call_ok(&svc, &prover, "inspect_task", args).await;
    assert_eq!(failures["task_id"], "t1");
    assert!(!failures["entries"].as_array().unwrap().is_empty());
    for bad in [
        json!({"task_id": "t1"}),
        json!({"view": "bogus", "task_id": "t1"}),
    ] {
        call_bad(&svc, &planner, "inspect_task", bad, "inspect_task").await;
    }

    // 11. task_notes: post + list + bad action.
    let args = json!({"action": "post", "task_id": "t1", "content": "orthogonal note"});
    let posted = call_ok(&svc, &prover, "task_notes", args).await;
    assert_eq!(posted["content"], "orthogonal note");
    let args = json!({"action": "list", "task_id": "t1"});
    let listed_notes = call_ok(&svc, &prover, "task_notes", args).await;
    assert_eq!(listed_notes["notes"].as_array().unwrap().len(), 1);
    for bad in [
        json!({"task_id": "t1"}),
        json!({"action": "bogus", "task_id": "t1"}),
    ] {
        call_bad(&svc, &prover, "task_notes", bad, "task_notes").await;
    }

    // 12. notices: list + ack + bad action.
    let args = json!({"action": "list", "unread": true});
    let notice_list = call_ok(&svc, &prover, "notices", args).await;
    assert_eq!(notice_list["operation"], "list_global_notices");
    assert!(notice_list["args"].get("action").is_none());
    let args = json!({"action": "ack", "notice_id": 7});
    let notice_ack = call_ok(&svc, &prover, "notices", args).await;
    assert_eq!(notice_ack["operation"], "acknowledge_global_notice");
    assert!(notice_ack["args"].get("action").is_none());
    for bad in [json!({}), json!({"action": "publish"})] {
        call_bad(&svc, &prover, "notices", bad, "notices").await;
    }

    // 13. manage_task: create + update_policy + bad action.
    let args = json!({"action": "create", "module_name": "A.B", "frozen_statement": "True"});
    let created = call_ok(&svc, &planner, "manage_task", args).await;
    assert_eq!(created["tool"], "create_task");
    assert!(created["args"].get("action").is_none());
    let args = json!({"action": "update_policy", "task_id": "t1", "priority": 80});
    let updated = call_ok(&svc, &planner, "manage_task", args).await;
    assert_eq!(updated["tool"], "update_task_policy");
    assert!(updated["args"].get("action").is_none());
    for bad in [json!({}), json!({"action": "delete"})] {
        call_bad(&svc, &planner, "manage_task", bad, "manage_task").await;
    }

    // 14. update_node: guidance, routing, dispatch, force_release + bad action.
    let cases = [
        (
            "guidance",
            "set_node_guidance",
            json!({"node_id": "n_direct", "guidance": "hint"}),
        ),
        (
            "routing",
            "set_node_routing",
            json!({"node_id": "n_direct", "difficulty": "hard"}),
        ),
        (
            "dispatch",
            "set_node_dispatch",
            json!({"node_ids": ["n_direct"], "paused": true}),
        ),
        (
            "force_release",
            "force_release_node",
            json!({"node_id": "n_direct"}),
        ),
    ];
    for (action, expected_tool, mut args) in cases {
        args["action"] = json!(action);
        let out = call_ok(&svc, &planner, "update_node", args).await;
        assert_eq!(out["tool"], expected_tool, "{action}");
        assert!(out["args"].get("action").is_none(), "{action}");
    }
    for bad in [json!({}), json!({"action": "bogus"})] {
        call_bad(&svc, &planner, "update_node", bad, "update_node").await;
    }

    // 15. replan_node: propose (target_node_id & node_id), list, execute, default.
    let args = json!({
        "action": "propose",
        "target_node_id": "n_direct",
        "glue_proof": "by trivial",
        "rationale": "simpler split"
    });
    let prop_target = call_ok(&svc, &prover, "replan_node", args).await;
    assert_eq!(prop_target["operation"], "propose_replan");
    assert!(prop_target["args"].get("action").is_none());
    assert_eq!(prop_target["args"]["target_node_id"], "n_direct");

    let args = json!({
        "action": "propose",
        "node_id": "n_direct",
        "glue_proof": "by trivial",
        "rationale": "alias node_id"
    });
    let prop_alias = call_ok(&svc, &prover, "replan_node", args).await;
    assert_eq!(prop_alias["operation"], "propose_replan");
    assert_eq!(prop_alias["args"]["target_node_id"], "n_direct");

    let args = json!({"action": "list", "task_id": "t1"});
    let prop_list = call_ok(&svc, &prover, "replan_node", args).await;
    assert_eq!(prop_list["operation"], "list_replan_proposals");
    assert!(prop_list["args"].get("action").is_none());

    let args = json!({"action": "execute", "node_id": "n_direct"});
    let exec_explicit = call_ok(&svc, &planner, "replan_node", args).await;
    assert_eq!(exec_explicit["tool"], "replan_node");
    assert!(exec_explicit["args"].get("action").is_none());

    let args = json!({"node_id": "n_direct"});
    let exec_default = call_ok(&svc, &planner, "replan_node", args).await;
    assert_eq!(exec_default["tool"], "replan_node");

    let bad = json!({"action": "bogus"});
    call_bad(&svc, &planner, "replan_node", bad, "replan_node").await;
    fx.finish().await;
}

#[tokio::test]
async fn strict_rbac_parity_blocks_every_privilege_escalation_across_roles() {
    let Some((fx, _repo, svc)) = build_fixture(true).await else {
        return;
    };
    let non_planners = [
        ("prover", session("ada", "prover")),
        ("researcher", session("res", "researcher")),
        ("instance_prover", instance_session("ada", "prover")),
        ("instance_planner", instance_session("lead", "planner")),
    ];

    for (label, caller) in &non_planners {
        let forbidden_calls = [
            // Planner-only canonical tools reject before probing action arguments.
            ("manage_task", json!({})),
            ("manage_task", json!({"action": "bogus"})),
            ("manage_task", json!({"action": "create"})),
            (
                "manage_task",
                json!({"action": "update_policy", "task_id": "t1"}),
            ),
            ("update_node", json!({})),
            ("update_node", json!({"action": "bogus"})),
            (
                "update_node",
                json!({"action": "guidance", "node_id": "n_direct"}),
            ),
            (
                "update_node",
                json!({"action": "dispatch", "node_ids": ["n_direct"], "paused": true}),
            ),
            // replan_node without action or with action="execute" must return -32003.
            ("replan_node", json!({"node_id": "n_direct"})),
            (
                "replan_node",
                json!({"action": null, "node_id": "n_direct"}),
            ),
            (
                "replan_node",
                json!({"action": "execute", "node_id": "n_direct"}),
            ),
            // Planner-only views on shared read tools must return -32003.
            ("list_work", json!({"view": "tasks"})),
            ("list_work", json!({"view": "dispatch_queue"})),
            ("inspect_task", json!({"view": "summary", "task_id": "t1"})),
            ("inspect_task", json!({"view": "overview", "task_id": "t1"})),
            ("inspect_task", json!({"view": "merged", "task_id": "t1"})),
            // Legacy planner & admin aliases must return -32003.
            ("create_task", json!({})),
            ("get_task_summary", json!({"task_id": "t1"})),
            (
                "publish_global_notice",
                json!({"request_key": "k", "body": "b"}),
            ),
            ("revoke_global_notice", json!({"notice_id": 1})),
        ];
        for (name, args) in forbidden_calls {
            let reply = call_raw(&svc, caller, name, args.clone()).await;
            assert_eq!(
                reply["error"]["code"], -32003,
                "{label} calling {name}({args}) must get -32003, got {reply}"
            );
        }
    }

    // Instance sessions only see 13 prover tools even if primary_role is planner.
    let inst = instance_session("ada", "planner");
    let list_req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let McpOutcome::Reply(listed) = svc.dispatch(&inst, &list_req, 1_000.0).await else {
        panic!("expected reply");
    };
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 13);

    let inst_prover = instance_session("ada", "prover");
    let args = json!({"view": "open_nodes", "task_id": "t1"});
    call_ok(&svc, &inst_prover, "list_work", args).await;
    let args = json!({"view": "failures", "task_id": "t1"});
    call_ok(&svc, &inst_prover, "inspect_task", args).await;
    call_ok(&svc, &inst_prover, "notices", json!({"action": "list"})).await;
    let args = json!({"action": "ack", "notice_id": 1});
    call_ok(&svc, &inst_prover, "notices", args).await;
    let args = json!({"action": "list", "task_id": "t1"});
    call_ok(&svc, &inst_prover, "replan_node", args).await;
    let args = json!({
        "action": "propose",
        "target_node_id": "n_direct",
        "glue_proof": "by trivial",
        "rationale": "ok"
    });
    call_ok(&svc, &inst_prover, "replan_node", args).await;

    // Planner is rejected on legacy admin tools; Admin is allowed.
    let planner = session("lead", "planner");
    let admin = session("root", "admin");
    let admin_calls = [
        (
            "publish_global_notice",
            json!({"request_key": "k1", "body": "notice"}),
        ),
        ("revoke_global_notice", json!({"notice_id": 1})),
    ];
    for (name, args) in admin_calls {
        let denied = call_raw(&svc, &planner, name, args.clone()).await;
        assert_eq!(denied["error"]["code"], -32003, "planner {name}");
        call_ok(&svc, &admin, name, args).await;
    }

    // Verifier roles remain completely barred from MCP.
    for role in VERIFIER_ROLES {
        let caller = session("v", role);
        let denied = call_raw(&svc, &caller, "claim_node", json!({})).await;
        assert_eq!(denied["error"]["code"], -32003, "{role}");
    }
    fx.finish().await;
}

#[tokio::test]
async fn legacy_aliases_remain_callable_while_absent_from_tools_list() {
    let Some((fx, _repo, svc)) = build_fixture(true).await else {
        return;
    };
    let admin = session("root", "admin");
    let list_req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let McpOutcome::Reply(listed) = svc.dispatch(&admin, &list_req, 1_000.0).await else {
        panic!("expected reply");
    };
    let advertised: BTreeSet<String> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(advertised.len(), 15);

    assert!(!advertised.contains("claim_next_node"));
    let args = json!({"agent_id": "root:1", "task_id": "t1"});
    let claimed = call_ok(&svc, &admin, "claim_next_node", args).await;
    let node_id = claimed["node_id"].as_str().unwrap().to_owned();

    let legacy_calls = [
        ("get_decomposition_guide", json!({})),
        ("get_model_tiers", json!({})),
        (
            "report_presence",
            json!({"model_id": "gpt-6.2-astra", "harness": "codex"}),
        ),
        ("list_global_notices", json!({})),
        ("acknowledge_global_notice", json!({"notice_id": 1})),
        (
            "publish_global_notice",
            json!({"request_key": "k2", "body": "hello"}),
        ),
        ("revoke_global_notice", json!({"notice_id": 1})),
        (
            "propose_replan",
            json!({"target_node_id": node_id, "glue_proof": "by trivial", "rationale": "r"}),
        ),
        ("list_replan_proposals", json!({"task_id": "t1"})),
        ("post_note", json!({"task_id": "t1", "content": "hi"})),
        ("list_notes", json!({"task_id": "t1"})),
        ("get_allowed_import_signatures", json!({"task_id": "t1"})),
        (
            "search_task_imports",
            json!({"task_id": "t1", "query": "demo"}),
        ),
        ("search_toolkit_catalog", json!({"query": "demo"})),
        ("search_verified_lemmas", json!({"query": "n_verified"})),
        ("list_failure_history", json!({"task_id": "t1"})),
        ("list_open_nodes", json!({"task_id": "t1"})),
        ("list_active_leases", json!({})),
        (
            "renew_lease",
            json!({"node_id": node_id, "agent_id": "root:1"}),
        ),
        ("get_lease_status", json!({"node_id": node_id})),
        (
            "verify_draft",
            json!({"node_id": node_id, "agent_id": "root:1", "proof_body": "by trivial"}),
        ),
        ("list_tasks", json!({})),
        ("get_task_summary", json!({"task_id": "t1"})),
        ("get_task_overview", json!({"task_id": "t1"})),
        ("get_merged_proof", json!({"task_id": "t1"})),
        ("get_dispatch_queue", json!({})),
        (
            "create_task",
            json!({"module_name": "A.B", "frozen_statement": "True"}),
        ),
        ("update_task_policy", json!({"task_id": "t1"})),
        ("set_node_guidance", json!({"node_id": node_id})),
        ("set_node_routing", json!({"node_id": node_id})),
        (
            "set_node_dispatch",
            json!({"node_ids": [node_id], "paused": false}),
        ),
        ("force_release_node", json!({"node_id": node_id})),
        ("get_leaderboard", json!({})),
        ("get_task_credits", json!({"task_id": "t1"})),
        ("get_cluster_verifiers", json!({})),
        ("resolve_failure_aggregate", json!({"aggregate_id": 1})),
        (
            "review_replan_proposal",
            json!({"proposal_id": "p1", "decision": "reject"}),
        ),
        (
            "review_count_counterexample",
            json!({
                "node_id": node_id,
                "failure_id": 1,
                "decision": "dismiss",
                "review_note": "ok"
            }),
        ),
    ];

    for (name, args) in legacy_calls {
        assert!(
            !advertised.contains(name),
            "legacy alias {name} must not appear in tools/list"
        );
        call_ok(&svc, &admin, name, args).await;
    }

    // Retired tools still fail with JSON-RPC -32602.
    for retired in [
        "list_exploration",
        "reflect_route",
        "run_red_team_audit",
        "get_metacognition_report",
    ] {
        let reply = call_raw(&svc, &admin, retired, json!({})).await;
        assert_eq!(reply["error"]["code"], -32602, "{retired}");
    }
    fx.finish().await;
}
