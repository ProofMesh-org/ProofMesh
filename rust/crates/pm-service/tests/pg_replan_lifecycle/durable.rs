use super::*;
use pm_data::{ExternalVerifierRepository, NodeWriteRepository};
use std::time::Duration;

#[path = "approval_prune.rs"]
mod approval_prune;

#[path = "capacity.rs"]
mod capacity;

#[path = "operation.rs"]
mod operation;

fn session(role: &str, name: &str) -> McpSession {
    McpSession::from_auth(AuthContext {
        member_id: Some(name.into()),
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.to_string()]),
        ..Default::default()
    })
}

fn host(
    pool: &PgPoolHandle,
    api: &Arc<MockTrustedApi>,
) -> (
    McpService<PgRepositories>,
    Arc<ExternalVerifierBridge<PgRepositories>>,
) {
    let repo = PgRepositories::new(pool.clone());
    let bridge = Arc::new(
        ExternalVerifierBridge::new(repo.clone(), api.clone())
            .with_glue_inline_wait(Duration::ZERO),
    );
    let tools =
        RepositoryPlannerTools::new(repo.clone(), "lean").with_external_verifier(bridge.clone());
    let config = McpConfig::default()
        .with_external_verifier(bridge.clone())
        .with_planner_tools(Arc::new(tools));
    (McpService::new(repo, config), bridge)
}

async fn seed(pool: &PgPoolHandle) -> Arc<MockTrustedApi> {
    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, owner_planner)
         VALUES ('t', 'Demo.Replan', 'theorem root_goal : True', '[\"Mathlib\"]', 'lean', 'Planner');
         INSERT INTO nodes(task_id, node_id, parent_node_id, status, statement, imports) VALUES
         ('t', 'root', NULL, 'DECOMPOSED', 'theorem root_goal : True', '[\"Mathlib\"]'),
         ('t', 'kept', 'root', 'VERIFIED', 'True', '[\"Mathlib\"]'),
         ('t', 'branch', 'root', 'LEASED', 'True', '[\"Mathlib\"]');
         UPDATE nodes SET lease_epoch=4, claimed_by='Other:1', lease_expires_at=500,
             initial_activity_deadline_at=400, max_verify_attempts=2, verify_attempts_used=2
             WHERE node_id='branch';"
    ).execute(pool.pool()).await.unwrap();
    let api = Arc::new(MockTrustedApi::passing());
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    api
}

fn pass(api: &MockTrustedApi) {
    api.set_status(TrustedJobStatus::Completed {
        outcome: "passed".into(),
        trusted: true,
        failure_class: None,
        verified: true,
        receipt_json: json!({"verified": true}),
    });
}

#[tokio::test]
async fn unnamed_host_cannot_review_its_mcp_proposal() {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{ApplyReplanDecompositionRequest, RejectReplanProposalInput};
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (mcp, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = PlannerWriteService::new(repo.clone()).with_external_verifier(bridge);
    let auth = AuthService::new(
        repo.clone(),
        StaticTokenConfig {
            host_token: Some("test-host".into()),
            ..Default::default()
        },
    );
    let credential = || Credentials::Bearer("test-host");
    let proposer = McpSession::from_auth(auth.authenticate_mcp(credential(), 100.).await.unwrap());
    let response = call_tool(
        &mcp,
        &proposer,
        "replan_node",
        json!({
            "action": "propose", "node_id": "root", "keep_children": ["kept"],
            "glue_proof": "by exact kept", "rationale": "retain the verified branch"
        }),
        100.,
    )
    .await;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let body = decode_tool_json(&response);
    let id = body["proposal_id"].as_str().unwrap();
    let proposal = repo.get_replan_proposal(id).await.unwrap().unwrap();
    assert_eq!(proposal.proposer_member, "anonymous");

    let actor = auth
        .authenticate_strict(credential(), 101.)
        .await
        .unwrap()
        .to_planner_actor()
        .unwrap();
    assert_eq!(actor.member_id, None);
    let before = api.enqueue_count();
    let approval = planner
        .approve_replan_proposal(&actor, Some("t"), id, "", 101.)
        .await;
    let rejection = planner
        .reject_replan_proposal_for_task(
            &actor,
            Some("t"),
            RejectReplanProposalInput {
                proposal_id: id.into(),
                review_note: String::new(),
                small_case: String::new(),
                counterexample: String::new(),
            },
            102.,
        )
        .await;
    assert_eq!(api.enqueue_count(), before);

    // Bypass the service to exercise both checks under FOR UPDATE. A reviewer
    // label in the write request cannot substitute for the authenticated actor.
    let context = repo
        .load_decomposition_verification_context(&proposal.target_node_id, &proposal.keep_children)
        .await
        .unwrap()
        .unwrap();
    let apply = repo
        .apply_replan_decomposition(
            &actor,
            &ApplyReplanDecompositionRequest {
                target_node_id: proposal.target_node_id.clone(),
                expected_version: Some(proposal.target_version),
                expected_context_digest: context.replan_context_digest().unwrap(),
                keep_children: proposal.keep_children.clone(),
                shared_child_ids: vec![],
                children: vec![],
                glue_proof: proposal.glue_proof.clone(),
                glue_helpers: String::new(),
                parent_imports: vec![],
                proposal_id: Some(id.into()),
                reviewer: Some("Planner".into()),
                review_note: String::new(),
                now: 103.,
            },
        )
        .await;
    let reject = repo
        .reject_replan_proposal(&actor, id, "Planner", "", 104.)
        .await;
    for error in [
        approval.unwrap_err(),
        rejection.unwrap_err(),
        apply.unwrap_err(),
        reject.unwrap_err(),
    ] {
        assert!(
            matches!(error, DomainError::Forbidden(ref code) if code == "named_member_required"),
            "{error:?}"
        );
    }
    assert_eq!(
        repo.get_replan_proposal(id).await.unwrap().unwrap(),
        proposal
    );

    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let approved = planner
        .approve_replan_proposal(&owner, Some("t"), id, "", 105.)
        .await
        .unwrap();
    assert_eq!(approved["proposal_status"], "APPROVED", "{approved}");
    assert_eq!(approved["reviewed_by"], "Planner");
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_proposal_is_private_resumable_and_never_charges_the_lease() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let mut proposer = session("prover", "Contributor");
    proposer.auth.instance_enabled = Some(true);
    proposer.auth.agent_id = Some("Contributor:1".into());
    proposer.instance_session = Some("instance-one".into());
    let args = json!({
        "action": "propose", "node_id": "branch",
        "child_specs": [{"node_id": "piece", "statement": "True"}],
        "glue_proof": "by exact piece", "rationale": "split a stalled branch"
    });
    let (a, b) = tokio::join!(
        call_tool(&service, &proposer, "replan_node", args.clone(), 100.0),
        call_tool(&service, &proposer, "replan_node", args.clone(), 100.0),
    );
    assert_eq!(a["result"]["isError"], true, "{a}");
    let pending = decode_tool_json(&a);
    assert_eq!(pending, decode_tool_json(&b));
    assert_eq!(pending["error_code"], "REPLAN_VERIFICATION_PENDING");
    let id = pending["job_id"].as_str().unwrap();
    assert_eq!(api.enqueue_count(), 1);
    let record: (String, String, i32, i32, bool) = sqlx::query_as(
        "SELECT job_id, verifier_request_id, node_version, lease_epoch, pending
         FROM external_verification_jobs WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        record,
        (
            id.into(),
            pending["request_id"].as_str().unwrap().into(),
            1,
            0,
            true
        )
    );
    drop(service);

    pass(&api);
    let (restarted, _) = host(&pool, &api);
    let mut different_instance = proposer.clone();
    different_instance.instance_session = Some("instance-two".into());
    for denied in [session("prover", "Stranger"), different_instance] {
        assert!(matches!(
            restarted
                .get_verification_job_http(&denied, id, 120.0)
                .await,
            Err(DomainError::Forbidden(_))
        ));
    }
    let still_pending: bool = sqlx::query_scalar("SELECT pending FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert!(
        still_pending,
        "read authorization must precede reconciliation"
    );
    let poll = call_tool(
        &restarted,
        &proposer,
        "get_verification_job",
        json!({"job_id": id}),
        121.0,
    )
    .await;
    let verdict = decode_tool_json(&poll);
    assert_eq!(verdict["pending"], false);
    assert_eq!(verdict["result"]["verified"], true);
    assert_eq!(verdict["result"]["verification_only"], true);
    let proposals: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(proposals, 0);
    let (a, b) = tokio::join!(
        call_tool(&restarted, &proposer, "replan_node", args.clone(), 122.0),
        call_tool(&restarted, &proposer, "replan_node", args, 123.0),
    );
    assert_eq!(a["result"]["isError"], false, "{a}");
    assert_eq!(decode_tool_json(&a), decode_tool_json(&b));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM external_verification_jobs),
                (SELECT count(*) FROM replan_proposals WHERE status='PENDING'),
                (SELECT count(*) FROM verifications WHERE tier='GLUE' AND counts_toward_job_outcome=0)",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(counts, (1, 1, 1));
    let lease: (String, i32, f64, f64, i32) = sqlx::query_as(
        "SELECT claimed_by, lease_epoch, lease_expires_at, initial_activity_deadline_at,
                verify_attempts_used FROM nodes WHERE node_id='branch'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(lease, ("Other:1".into(), 4, 500.0, 400.0, 2));
    let status = PgRepositories::new(pool.clone())
        .get_lease_status("branch", Some("Contributor:1"), 124.0)
        .await
        .unwrap()
        .unwrap();
    assert!(status.latest_submission_state.is_none());
    assert_eq!(api.enqueue_count(), 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn missing_dispatch_is_recovered_once_across_hosts_after_the_grace_period() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (original, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let first =
        decode_tool_json(&call_tool(&original, &planner, "replan_node", args.clone(), 100.0).await);
    assert_eq!(first["pending"], true);
    drop(original);
    // Recreate the durable state left by a crash after reservation but before POST.
    sqlx::query("UPDATE external_verification_jobs SET verifier_request_id='pending-restart'")
        .execute(pool.pool())
        .await
        .unwrap();
    let request = api.requests.lock().unwrap().pop().unwrap();
    let (a, _) = host(&pool, &api);
    let (b, _) = host(&pool, &api);
    let early = call_tool(&a, &planner, "replan_node", args.clone(), 110.0).await;
    assert_eq!(decode_tool_json(&early), first);
    assert_eq!(api.enqueue_count(), 1);
    let (a, b) = tokio::join!(
        call_tool(&a, &planner, "replan_node", args.clone(), 140.0),
        call_tool(&b, &planner, "replan_node", args, 140.0),
    );
    assert_eq!(decode_tool_json(&a), first);
    assert_eq!(decode_tool_json(&b), first);
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(api.requests.lock().unwrap().as_slice(), &[request]);
    let recovered: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM external_verification_jobs WHERE replan_resend_at IS NOT NULL
         AND verifier_request_id=$1 AND pending",
    )
    .bind(first["request_id"].as_str().unwrap())
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(recovered, 1);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn sweeper_expires_orphaned_replans_but_respects_resends_and_acknowledgements() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, bridge) = host(&pool, &api);
    let repo = PgRepositories::new(pool.clone());
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let mut reservations = Vec::new();
    for _ in 0..2 {
        let first = decode_tool_json(
            &call_tool(&service, &planner, "replan_node", args.clone(), 100.0).await,
        );
        let id = first["job_id"].as_str().unwrap();
        sqlx::query("UPDATE external_verification_jobs SET verifier_request_id = 'pending-' || job_id WHERE job_id=$1")
            .bind(id).execute(pool.pool()).await.unwrap();
        sqlx::query("UPDATE nodes SET version=version+1 WHERE node_id='root'")
            .execute(pool.pool())
            .await
            .unwrap();
        let job = repo.get_external_job(id).await.unwrap().unwrap();
        reservations.push(job);
    }
    api.requests.lock().unwrap().clear();
    let resent = &reservations[0];
    let orphan = &reservations[1];
    assert_eq!(bridge.reconcile_pending_mcp_jobs(140.0).await, 0);
    assert!(repo
        .claim_replan_resend(resent, 155.0, 125.0)
        .await
        .unwrap());
    assert_eq!(bridge.reconcile_pending_mcp_jobs(165.0).await, 1);
    assert!(
        repo.get_external_job(&resent.job_id)
            .await
            .unwrap()
            .unwrap()
            .pending
    );
    let expired = repo
        .get_external_job(&orphan.job_id)
        .await
        .unwrap()
        .unwrap();
    assert!(expired.is_retryable_failure());
    assert_eq!(expired.status, "DONE");
    assert!(!repo
        .claim_replan_resend(&expired, 200.0, 170.0)
        .await
        .unwrap());

    // A positive probe can attach the request while another host holds a stale 404.
    let request: VerifierRequestEnvelope =
        serde_json::from_str(&resent.verifier_request_json).unwrap();
    repo.attach_external_job_request(
        &resent.job_id,
        &request.request_id,
        &resent.verifier_request_json,
        166.0,
    )
    .await
    .unwrap()
    .unwrap();
    let current = repo
        .expire_missing_replan_job(resent, 180.0, "{}", 210.0)
        .await
        .unwrap()
        .unwrap();
    assert!(current.pending);
    assert_eq!(current.verifier_request_id, request.request_id);
    let runs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM verifications WHERE tier='GLUE' AND execution_class='ENV_FAULT'
         AND counts_toward_job_outcome=0",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(runs, 1);
    assert_eq!(api.enqueue_count(), 2);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_execute_rechecks_ownership_target_and_child_context_before_commit() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let planner = session("planner", "Planner");
    let args = json!({
        "action": "execute", "node_id": "root", "keep_children": ["kept"],
        "child_specs": [{"node_id": "replacement", "statement": "True"}],
        "glue_proof": "by trivial"
    });
    let first =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 100.0).await);
    assert_eq!(first["pending"], true);
    assert_eq!(first["target_version"], 1);
    drop(service);
    pass(&api);
    let (service, bridge) = host(&pool, &api);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(130.0).await, 1);
    sqlx::query("UPDATE tasks SET owner_planner='Successor' WHERE task_id='t'")
        .execute(pool.pool())
        .await
        .unwrap();
    let denied = call_tool(&service, &planner, "replan_node", args.clone(), 131.0).await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert_eq!(api.enqueue_count(), 1);
    let untouched: (i32, String) = sqlx::query_as(
        "SELECT r.version, b.status FROM nodes r, nodes b WHERE r.node_id='root' AND b.node_id='branch'",
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(untouched, (1, "LEASED".into()));

    // A different shared/retained statement must invalidate the prior pass
    // even when the target version itself has not moved.
    sqlx::raw_sql(
        "UPDATE tasks SET owner_planner='Planner' WHERE task_id='t';
         UPDATE nodes SET statement='True ∧ True' WHERE node_id='kept';",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    api.set_status(TrustedJobStatus::Pending {
        state: "queued".into(),
    });
    let second =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 132.0).await);
    assert_ne!(first["job_id"], second["job_id"]);
    assert_eq!(second["target_version"], 1);
    sqlx::query("UPDATE nodes SET version = version + 1 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let third =
        decode_tool_json(&call_tool(&service, &planner, "replan_node", args.clone(), 133.0).await);
    assert_ne!(second["job_id"], third["job_id"]);
    assert_eq!(third["target_version"], 2);
    // Force a change between receipt and graph write, after the service's
    // final preflight. Only the transaction's locked comparison can catch it.
    sqlx::raw_sql(
        "CREATE FUNCTION drift_kept() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN UPDATE nodes SET statement='True' WHERE node_id='kept'; RETURN NEW; END; $$;
         CREATE TRIGGER drift_after_verdict AFTER UPDATE ON external_verification_jobs
         FOR EACH ROW WHEN (OLD.pending AND NOT NEW.pending) EXECUTE FUNCTION drift_kept();",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    pass(&api);
    let stale = call_tool(&service, &planner, "replan_node", args.clone(), 134.0).await;
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("context changed"),
        "{stale}"
    );
    let version: i32 = sqlx::query_scalar("SELECT version FROM nodes WHERE node_id='root'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(version, 2);
    assert_eq!(api.enqueue_count(), 3);
    let applied = call_tool(&service, &planner, "replan_node", args, 135.0).await;
    assert_eq!(applied["result"]["isError"], false, "{applied}");
    assert_eq!(decode_tool_json(&applied)["version"], 3);
    assert_eq!(api.enqueue_count(), 4);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_faults_reach_job_readers_without_creating_proposals() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    let (service, _) = host(&pool, &api);
    let proposer = session("prover", "Contributor");
    for (class, code) in [
        ("resource_limit", "RESOURCE_LIMIT"),
        ("timeout", "TRANSPORT_TIMEOUT"),
        ("environment", "WORKER_ENV_FAULT"),
        ("exhausted", "VERIFIER_EXHAUSTED"),
        ("invalid_input", "INVALID_INPUT"),
    ] {
        api.set_status(TrustedJobStatus::Pending {
            state: "queued".into(),
        });
        let pending = decode_tool_json(
            &call_tool(
                &service,
                &proposer,
                "replan_node",
                json!({
                    "action": "propose", "node_id": "branch",
                    "child_specs": [{"node_id": "piece", "statement": "True"}],
                    "glue_proof": "by exact piece", "rationale": "split a stalled branch"
                }),
                100.0,
            )
            .await,
        );
        assert_eq!(pending["pending"], true, "{pending}");
        api.set_status(if class == "exhausted" {
            TrustedJobStatus::Exhausted
        } else {
            TrustedJobStatus::Completed {
                outcome: "infra_fault".into(),
                trusted: false,
                verified: false,
                failure_class: Some(class.into()),
                receipt_json: json!({"attempt": 1, "detail": "/private/source.lean"}),
            }
        });
        let poll = call_tool(
            &service,
            &proposer,
            "get_verification_job",
            json!({
                "job_id": pending["job_id"]
            }),
            101.0,
        )
        .await;
        let job = decode_tool_json(&poll);
        let result = &job["result"];
        assert_eq!(job["pending"], false);
        assert_eq!(result["error_code"], code);
        assert_eq!(result["request_id"], pending["request_id"]);
        assert_eq!(result["verified"], false);
        assert_eq!(result["trusted"], false);
        assert_eq!(result["compiler_checked"], false);
        assert!(!poll.to_string().contains("/private/"));
    }
    let faults: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM verifications WHERE tier='GLUE' AND guard_ok=0 AND counts_toward_job_outcome=0"
    ).fetch_one(pool.pool()).await.unwrap();
    assert_eq!(faults, 5);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM replan_proposals")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_legacy_reviewed_proposal_replay_preserves_pending_revision() {
    use pm_data::PlannerWriteRepository;
    use sha2::{Digest, Sha256};

    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let repo = PgRepositories::new(pool.clone());
    let (original, _) = host(&pool, &api);
    let author = session("prover", "Contributor");
    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let args = json!({
        "action": "propose", "node_id": "branch",
        "child_specs": [{"node_id": "piece", "statement": "True"}],
        "glue_proof": "by exact piece", "rationale": "split a stalled branch"
    });
    let old =
        decode_tool_json(&call_tool(&original, &author, "replan_node", args.clone(), 100.).await);
    let old_id = old["proposal_id"].as_str().unwrap();
    drop(original);

    // Reconstruct the v4.6.1 reservation independently. A replay against a
    // job keyed only by the current implementation would miss upgrade drift.
    let mut legacy = api.payloads.lock().unwrap()[0].clone();
    legacy.request.request_id.clear();
    legacy.request.delivery_id.clear();
    legacy.submitter_member_id = None;
    let intent: String = sqlx::query_scalar("SELECT payload_json FROM external_verification_jobs")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    let actor = PlannerActor {
        role: "prover".into(),
        member_id: Some("Contributor".into()),
    };
    let key = serde_json::to_vec(&(
        "pm-replan-job-v1",
        actor,
        &author.auth.agent_id,
        &author.instance_session,
        serde_json::from_str::<Value>(&intent).unwrap(),
        &legacy,
    ))
    .unwrap();
    let digest = hex::encode(Sha256::digest(key));
    let request_id = format!("pmreplan-{digest}-0");
    legacy.request.request_id = request_id.clone();
    legacy.request.delivery_id = request_id.clone();
    sqlx::query(
        "UPDATE external_verification_jobs SET submission_id=$1, request_digest=$2,
        verifier_request_id=$3, verifier_request_json=$4",
    )
    .bind(format!("replan_{digest}_0"))
    .bind(&digest)
    .bind(&request_id)
    .bind(json!(legacy.request).to_string())
    .execute(pool.pool())
    .await
    .unwrap();
    repo.reject_replan_proposal(&owner, old_id, "Planner", "revise the proof", 101.)
        .await
        .unwrap();
    let reviewed = repo.get_replan_proposal(old_id).await.unwrap().unwrap();
    assert_eq!(reviewed.status, "REJECTED");

    let (upgraded, _) = host(&pool, &api);
    let mut revision = args.clone();
    revision["glue_proof"] = json!("by trivial");
    let newer =
        decode_tool_json(&call_tool(&upgraded, &author, "replan_node", revision, 102.).await);
    let new_id = newer["proposal_id"].as_str().unwrap();
    let pending = repo.get_replan_proposal(new_id).await.unwrap().unwrap();
    assert_eq!(pending.status, "PENDING");
    assert_eq!(
        api.payloads.lock().unwrap()[1]
            .submitter_member_id
            .as_deref(),
        Some("Contributor")
    );

    let replay = decode_tool_json(&call_tool(&upgraded, &author, "replan_node", args, 103.).await);
    assert_eq!(replay["proposal_id"], old_id);
    assert_eq!(replay["status"], "REJECTED");
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(
        repo.get_replan_proposal(old_id).await.unwrap().unwrap(),
        reviewed
    );
    assert_eq!(
        repo.get_replan_proposal(new_id).await.unwrap().unwrap(),
        pending
    );
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn replan_approval_preserves_anonymous_member_as_submitter() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let api = seed(&pool).await;
    pass(&api);
    let (service, bridge) = host(&pool, &api);
    let author = session("prover", "anonymous");
    let proposal = decode_tool_json(
        &call_tool(
            &service,
            &author,
            "replan_node",
            json!({
                "action": "propose", "node_id": "branch",
                "child_specs": [{"node_id": "piece", "statement": "True"}],
                "glue_proof": "by exact piece", "rationale": "split a stalled branch"
            }),
            100.,
        )
        .await,
    );
    let owner = session("planner", "Planner")
        .auth
        .to_planner_actor()
        .unwrap();
    let planner =
        PlannerWriteService::new(PgRepositories::new(pool.clone())).with_external_verifier(bridge);
    let approved = planner
        .approve_replan_proposal(
            &owner,
            Some("t"),
            proposal["proposal_id"].as_str().unwrap(),
            "",
            101.,
        )
        .await
        .unwrap();
    assert_eq!(approved["proposal_status"], "APPROVED");
    assert_eq!(api.enqueue_count(), 2);
    assert_eq!(
        api.payloads.lock().unwrap()[1]
            .submitter_member_id
            .as_deref(),
        Some("anonymous")
    );
    pool.close().await;
    cleanup.finish().await;
}
