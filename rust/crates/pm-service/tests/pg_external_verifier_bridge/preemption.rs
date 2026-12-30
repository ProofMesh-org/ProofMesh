//! Exercise the MCP tier resolver and real final-proof reservation together.
use super::*;

fn service(r: &BridgeRig) -> McpService<PgRepositories> {
    McpService::new(
        r.repo.clone(),
        McpConfig {
            lease_preemption_enabled: true,
            lease_preemption_hold_threshold_seconds: 10.,
            lease_preemption_grace_seconds: 20.,
            lease_preemption_claim_window_seconds: 30.,
            release_after_submit: true,
            max_active_leases_per_member: Some(1),
            ..Default::default()
        }
        .with_external_verifier(r.bridge.clone()),
    )
}

fn preempt(action: &str, model: &str) -> Value {
    json!({"action": action, "node_id":"n", "model_id":model, "model_family":"openai",
           "harness":"codex", "harness_version":"2", "available_minutes":5,
           "max_verify_attempts":3})
}

const REQUEST: &str = "request_preemption";
const EXECUTE: &str = "execute_preemption";
const HIGH: &str = "gpt-6-astra";
const LOW: &str = "gpt-6-luna";

#[tokio::test]
async fn mcp_rechecks_tiers_pauses_and_writes_execution_attribution_and_budgets() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    let db = r.pool.pool();
    sqlx::query("UPDATE nodes SET min_tier='S' WHERE node_id='n'")
        .execute(db)
        .await
        .unwrap();
    let s = service(&r);
    let ada = prover_session("Ada", "1");
    let bob = prover_session("Bob", "1");
    let original = json!({"node_id":"n","model_id":"claude-opus-5-5","model_family":"anthropic","harness":"cli","harness_version":"1"});
    assert_tool_ok_json(&mcp_call_tool(&s, &ada, "claim_node", original, T0).await);
    let call = async |action: &str, model: &str, now: f64| {
        mcp_call_tool(&s, &bob, "manage_lease", preempt(action, model), T0 + now).await
    };
    let denied = call(REQUEST, LOW, 10.).await;
    assert!(
        assert_tool_error_text(&denied).contains("minimum tier"),
        "{denied}"
    );
    // A member-specific downgrade must win even for a catalog S model.
    let tiers = pm_service::live::tiers::TierConfig {
        member_tier_overrides: [("Bob".into(), vec![(HIGH.into(), "B".into())])].into(),
        ..Default::default()
    };
    let live = pm_service::live::LiveService::new((), (), &Default::default(), tiers);
    let downgraded = McpService::new(
        r.repo.clone(),
        McpConfig {
            lease_preemption_enabled: true,
            lease_preemption_hold_threshold_seconds: 10.,
            model_tiers: live.model_tier_catalog(),
            ..Default::default()
        },
    );
    let restricted = async |action: &str, now: f64| {
        let mut args = preempt(action, HIGH);
        args["allowed_tiers"] = json!(["S"]);
        args["planner_override"] = json!(true);
        let denied = mcp_call_tool(&downgraded, &bob, "manage_lease", args, T0 + now).await;
        assert!(
            assert_tool_error_text(&denied).contains("minimum tier"),
            "{denied}"
        );
    };
    restricted(REQUEST, 10.).await;
    let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM global_notices")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(notices, 0);
    let pending = assert_tool_ok_json(&call(REQUEST, HIGH, 10.).await);
    assert_eq!(pending["grace_until"], T0 + 30.);
    assert!(assert_tool_error_text(&call(EXECUTE, LOW, 30.).await).contains("minimum tier"));
    restricted(EXECUTE, 30.).await;
    for (change, expected) in [
        ("UPDATE tasks SET dispatch_enabled=0", "task dispatch"),
        (
            "UPDATE tasks SET dispatch_enabled=1; UPDATE nodes SET dispatch_paused=1",
            "node dispatch",
        ),
    ] {
        sqlx::raw_sql(change).execute(db).await.unwrap();
        let denied = call(EXECUTE, HIGH, 31.).await;
        assert!(
            assert_tool_error_text(&denied).contains(expected),
            "{denied}"
        );
    }
    sqlx::query("UPDATE nodes SET dispatch_paused=0")
        .execute(db)
        .await
        .unwrap();
    let moved = assert_tool_ok_json(&call(EXECUTE, "gpt-6.2-astra", 32.).await);
    assert_eq!(moved["new_lease_epoch"], 2);
    let initialized: bool = sqlx::query_scalar(
        "SELECT (n.model_id,n.model_family,n.harness,n.harness_version) =
                ('gpt-6.2-astra','openai','codex','2')
            AND (s.model_id,s.model_family,s.harness,s.harness_version) =
                (n.model_id,n.model_family,n.harness,n.harness_version)
            AND n.claimed_by='Bob:1' AND s.agent_id=n.claimed_by AND s.member_key='Bob'
            AND n.lease_started_at=$1 AND s.started_at=$1 AND n.lease_expires_at=$1+300
            AND n.initial_activity_deadline_at=n.lease_expires_at
            AND n.session_deadline_at=n.lease_expires_at AND n.max_verify_attempts=3
            AND n.verify_attempts_used=0 AND s.outcome='ACTIVE'
         FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
         WHERE n.node_id='n' AND n.lease_epoch=2",
    )
    .bind(T0 + 32.)
    .fetch_one(db)
    .await
    .unwrap();
    assert!(initialized);
    r.finish().await;
}

#[tokio::test]
async fn mcp_low_tiers_need_current_skeleton_evidence_in_both_phases() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 900.).await;
    let s = service(&r);
    let bob = prover_session("Bob", "1");
    let call = async |action: &str, model: &str, t: f64| {
        mcp_call_tool(&s, &bob, "manage_lease", preempt(action, model), T0 + t).await
    };
    for model in ["glm-5.3", "unknown"] {
        assert!(assert_tool_error_text(&call(REQUEST, model, 10.).await)
            .contains("higher-tier skeleton"));
    }
    // Legacy receipts derive author tier from the session's model.
    sqlx::raw_sql(r#"INSERT INTO nodes(node_id,task_id,status,statement,imports)
        VALUES ('p','t','DECOMPOSED','True','[]');
        INSERT INTO contribution_sessions(task_id,node_id,lease_epoch,agent_id,member_key,model_id,started_at,last_activity_at,outcome)
        VALUES ('t','p',1,'maker','maker','gpt-6-luna',1,2,'DECOMPOSED');
        INSERT INTO submission_receipts(operation,member_id,agent_id,node_id,lease_epoch,submission_id,request_digest,result_json)
        VALUES ('submit_skeleton','maker','maker','p',1,'1','a','{"children":[{"node_id":"n"}]}')"#)
        .execute(r.pool.pool()).await.unwrap();
    assert_tool_ok_json(&call(REQUEST, "glm-5.3", 11.).await);
    sqlx::query("UPDATE nodes SET difficulty='hard' WHERE node_id='n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    assert!(assert_tool_error_text(&call(EXECUTE, "glm-5.3", 31.).await)
        .contains("higher-tier skeleton"));
    sqlx::query("UPDATE nodes SET difficulty='normal' WHERE node_id='n'")
        .execute(r.pool.pool())
        .await
        .unwrap();
    assert_tool_ok_json(&call(EXECUTE, "glm-5.3", 32.).await);
    r.finish().await;
}

#[tokio::test]
async fn mcp_final_proof_lock_survives_preemption_and_early_quota_release() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 900.).await;
    let s = service(&r);
    let ada = prover_session("Ada", "1");
    let bob = prover_session("Bob", "1");
    assert_tool_ok_json(
        &mcp_call_tool(&s, &bob, "manage_lease", preempt(REQUEST, HIGH), T0 + 10.).await,
    );
    let args = mcp_submit_args("n", "Ada:1", "by trivial", Some(1), Some("proof"));
    let job = assert_tool_ok_json(&mcp_call_tool(&s, &ada, "submit_proof", args, T0 + 11.).await);
    let release = json!({"action":"release_after_submit","job_id":job["job_id"]});
    assert_tool_ok_json(&mcp_call_tool(&s, &ada, "manage_lease", release, T0 + 12.).await);
    for action in [REQUEST, EXECUTE] {
        let rejected =
            mcp_call_tool(&s, &bob, "manage_lease", preempt(action, HIGH), T0 + 30.).await;
        assert!(
            assert_tool_error_text(&rejected).contains("VERIFYING"),
            "{rejected}"
        );
    }
    let lock: (String, String, String, bool) = sqlx::query_as(
        "SELECT n.status,n.claimed_by,q.job_id,q.released FROM proof_quota q
         JOIN nodes n USING(node_id) WHERE n.node_id='n' AND n.lease_epoch=1 AND n.verifying_job_id=q.job_id"
    ).fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(
        lock,
        (
            "VERIFYING".into(),
            "Ada:1".into(),
            job["job_id"].as_str().unwrap().into(),
            true
        )
    );
    r.api.set_completed("passed", true, None);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 31.).await, 1);
    let status: String = sqlx::query_scalar("SELECT status FROM nodes WHERE node_id='n'")
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
    assert_eq!(status, "VERIFIED");
    r.finish().await;
}

struct DraftAutoCloseApi {
    close_work_ids: BTreeSet<String>,
    enqueued: Arc<Mutex<Vec<VerifierLeanPayload>>>,
}

impl DraftAutoCloseApi {
    fn new(close_nodes: &[&str]) -> Self {
        let close_work_ids = close_nodes.iter().map(|id| (*id).to_string()).collect();
        Self {
            close_work_ids,
            enqueued: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn enqueued_snapshot(&self) -> Vec<(String, String, String)> {
        self.enqueued
            .lock()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p.request.capability.clone(),
                    p.request.work_id.clone(),
                    p.request.request_id.clone(),
                )
            })
            .collect()
    }
}

#[async_trait]
impl ExternalVerifierApi for DraftAutoCloseApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "env-test-1"))
    }

    fn supports_draft(&self) -> bool {
        true
    }

    async fn enqueue_trusted_lean(
        &self,
        payload: &VerifierLeanPayload,
    ) -> Result<String, DomainError> {
        let req_id = payload.request.request_id.clone();
        self.enqueued.lock().unwrap().push(payload.clone());
        Ok(req_id)
    }

    async fn enqueue_trusted_request(
        &self,
        _request: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(DomainError::ServiceUnavailable(
            "non-lean enqueue not expected".into(),
        ))
    }

    async fn poll_trusted_status(
        &self,
        request: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        if !self
            .enqueued
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.request.request_id == request.request_id)
        {
            return Err(DomainError::NotFound(request.request_id.clone()));
        }
        if request.capability == "lean4:l1-draft" {
            let outcome = if self.close_work_ids.contains(&request.work_id) {
                "passed"
            } else {
                "failed"
            };
            return Ok(TrustedJobStatus::DraftCompleted {
                outcome: outcome.into(),
                failure_class: (outcome == "failed").then(|| "proof_rejected".into()),
                detail: Some("recorded draft probe".into()),
                worker_id: Some("w-draft-1".into()),
                peak_rss_mb: None,
            });
        }
        Ok(TrustedJobStatus::Completed {
            outcome: "passed".into(),
            trusted: true,
            failure_class: None,
            verified: true,
            receipt_json: json!({"worker_id": "w-test-1", "detail": "recorded formal pass"}),
        })
    }
}

#[tokio::test]
async fn mcp_auto_close_clears_closed_keep_and_inherits_clock_for_sole_survivor() {
    let Some((pool, repo, cleanup)) = fixture(8).await else {
        return;
    };
    let api = Arc::new(DraftAutoCloseApi::new(&["easy1", "easy2"]));
    let bridge = Arc::new(ExternalVerifierBridge::new(repo.clone(), api.clone()));
    let svc = McpService::new(
        repo.clone(),
        McpConfig {
            native_decomposition: true,
            lease_preemption_enabled: true,
            lease_preemption_hold_threshold_seconds: 10.,
            lease_preemption_grace_seconds: 20.,
            lease_preemption_claim_window_seconds: 30.,
            max_active_leases_per_member: Some(4),
            ..Default::default()
        }
        .with_external_verifier(bridge.clone()),
    );
    let db = pool.pool();
    sqlx::query(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, allowed_imports, backend)
         VALUES ('t-ac', 'Demo', 'theorem t : True', '[\"Init\"]', '[\"Init\"]', 'lean')",
    )
    .execute(db)
    .await
    .unwrap();
    for nid in ["p1", "p2"] {
        sqlx::query(
            "INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status)
             VALUES ($1, 't-ac', '4 = 2 + 2', '[\"Init\"]', 'normal', 'OPEN')",
        )
        .bind(nid)
        .execute(db)
        .await
        .unwrap();
        repo.claim_node(
            &ClaimNodeRequest {
                node_id: nid.into(),
                agent_id: "Ada:1".into(),
                member_key: "Ada".into(),
                model_id: "gpt-6-astra".into(),
                model_family: "openai".into(),
                harness: "cli".into(),
                harness_version: "1".into(),
                lease_ttl_seconds: 900.,
                initial_activity_ttl_seconds: 900.,
                now: T0,
                ..Default::default()
            },
            &|_| false,
        )
        .await
        .unwrap();
    }
    let ada = prover_session("Ada", "1");
    let bob = prover_session("Bob", "1");

    // Case A: kept child `easy1` itself is auto-closed -> no ghost lease, `hard1` stays OPEN.
    let res_a = mcp_call_tool(
        &svc,
        &ada,
        "decompose_node",
        json!({
            "node_id": "p1",
            "mode": "refinement",
            "lease_epoch": 1,
            "submission_id": "ac-a",
            "keep_child_id": "easy1",
            "glue_proof": "by have _ := easy1; have _ := hard1; decide",
            "child_specs": [
                {"node_id": "easy1", "statement": "True ∧ True"},
                {"node_id": "hard1", "statement": "∀ a b : Nat, a * b = b * a"}
            ]
        }),
        T0 + 11.,
    )
    .await;
    let payload_a = assert_tool_ok_json(&res_a);
    assert_eq!(payload_a["status"], "DECOMPOSED");
    assert!(payload_a["kept_claim"].is_null());
    let easy1_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id='easy1')")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(!easy1_exists);
    let (hard1_status, hard1_started): (String, Option<f64>) =
        sqlx::query_as("SELECT status, lease_started_at FROM nodes WHERE node_id='hard1'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(hard1_status, "OPEN");
    assert!(hard1_started.is_none());

    // Case B: sibling `easy2` is auto-closed, leaving kept child `core2` as the sole remaining
    // obligation. `core2` must inherit `p2`'s hold clock (T0) while getting a fresh session start.
    assert_tool_ok_json(
        &mcp_call_tool(
            &svc,
            &bob,
            "manage_lease",
            json!({
                "action": REQUEST,
                "node_id": "p2",
                "model_id": HIGH,
                "model_family": "openai",
                "harness": "codex",
                "harness_version": "2"
            }),
            T0 + 10.,
        )
        .await,
    );
    let args_b = json!({
        "node_id": "p2",
        "mode": "refinement",
        "lease_epoch": 1,
        "submission_id": "ac-b",
        "keep_child_id": "core2",
        "glue_proof": "by have _ := easy2; have _ := core2; decide",
        "child_specs": [
            {"node_id": "easy2", "statement": "True ∧ True"},
            {"node_id": "core2", "statement": "∀ a b : Nat, a * b = b * a"}
        ]
    });
    let res_b = mcp_call_tool(&svc, &ada, "decompose_node", args_b.clone(), T0 + 12.).await;
    let payload_b = assert_tool_ok_json(&res_b);
    assert_eq!(payload_b["status"], "DECOMPOSED");
    assert_eq!(payload_b["kept_claim"]["node_id"], "core2");
    let easy2_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id='easy2')")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(!easy2_exists);

    // Verify Draft auto-close probes and `pminline-` formal rewrite actually executed.
    let enqueued_before_replay = api.enqueued_snapshot();
    for target in ["easy1", "hard1", "easy2", "core2"] {
        assert!(
            enqueued_before_replay
                .iter()
                .any(|(cap, work, _)| cap == "lean4:l1-draft" && work == target),
            "expected draft probe for {target}, got {enqueued_before_replay:?}"
        );
    }
    let inline_formal_count = enqueued_before_replay
        .iter()
        .filter(|(cap, _, req_id)| cap == "lean4:l1" && req_id.starts_with("pminline-"))
        .count();
    assert_eq!(
        inline_formal_count, 2,
        "expected two pminline- formal verifications, got {enqueued_before_replay:?}"
    );

    let (core_started, core_sess_started, core_epoch): (f64, f64, i32) = sqlx::query_as(
        "SELECT n.lease_started_at, s.started_at, n.lease_epoch
         FROM nodes n JOIN contribution_sessions s USING(node_id, lease_epoch)
         WHERE n.node_id='core2' AND s.outcome='ACTIVE'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(core_started, T0);
    assert!(core_sess_started >= T0 + 12.);
    assert_eq!(core_epoch, 1);

    // Replay `ac-b` through the real ExternalVerifierBridge: must be idempotent, preserve the
    // inherited hold clock and epoch, and enqueue zero extra verifier jobs.
    let counts_before: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM contribution_sessions),
                (SELECT count(*) FROM submission_receipts),
                (SELECT count(*) FROM external_verification_jobs)",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let replay_b =
        assert_tool_ok_json(&mcp_call_tool(&svc, &ada, "decompose_node", args_b, T0 + 12.5).await);
    assert_eq!(replay_b["replayed"], true);
    assert_eq!(replay_b["kept_claim"], payload_b["kept_claim"]);
    let counts_after: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM contribution_sessions),
                (SELECT count(*) FROM submission_receipts),
                (SELECT count(*) FROM external_verification_jobs)",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(counts_after, counts_before);
    assert_eq!(api.enqueued_snapshot().len(), enqueued_before_replay.len());
    let (core_started_after, core_epoch_after): (f64, i32) =
        sqlx::query_as("SELECT lease_started_at, lease_epoch FROM nodes WHERE node_id='core2'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(core_started_after, T0);
    assert_eq!(core_epoch_after, 1);

    // Bob can immediately request preemption on `core2` at T0 + 13 because T0 + 13 - T0 >= 10s.
    let preempt_core = assert_tool_ok_json(
        &mcp_call_tool(
            &svc,
            &bob,
            "manage_lease",
            json!({
                "action": REQUEST,
                "node_id": "core2",
                "model_id": HIGH,
                "model_family": "openai",
                "harness": "codex",
                "harness_version": "2"
            }),
            T0 + 13.,
        )
        .await,
    );
    assert_eq!(preempt_core["node_id"], "core2");
    assert_eq!(preempt_core["status"], "PENDING");

    cleanup.finish().await;
}
