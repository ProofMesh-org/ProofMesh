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

async fn assert_locked(r: &BridgeRig, node: &str, now: f64) {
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

#[tokio::test]
async fn four_slots_two_releases_expiry_takeover_reaper_and_offline_success() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    let s = service(&r, true);
    let views = ProverInstanceService::new(r.repo.clone(), 4);
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id)
        SELECT 'Ada',i,'Ada:'||i FROM generate_series(1,5) i",
    )
    .execute(r.pool.pool())
    .await
    .unwrap();
    for slot in 1..=7 {
        let id = slot.to_string();
        r.open_node("t", &id).await;
        if slot <= 4 {
            let mut req = claim(&id, "Ada", &id, T0);
            if slot <= 2 {
                req.lease_ttl_seconds = 60.;
                req.initial_activity_ttl_seconds = 60.;
            }
            r.repo.claim_node(&req, &|_| true).await.unwrap();
        }
    }
    let (a, b) = tokio::join!(final_job(&s, "1", "1"), final_job(&s, "2", "2"));
    let mut human = prover_session("Ada", "5");
    human.auth.agent_id = None;
    let full = mcp_call_tool(
        &s,
        &human,
        "claim_node",
        json!({"node_id":"7","agent_id":"Ada:5"}),
        T0 + 2.,
    )
    .await;
    let error: Value = serde_json::from_str(&assert_tool_error_text(&full)).unwrap();
    assert_eq!(error["verifying_jobs"].as_array().unwrap().len(), 2);
    assert_eq!(error["verifying_jobs"][0]["can_release_after_submit"], true);
    let now = T0 + 2000.;
    assert_eq!(
        r.repo.reclaim_if_leader(now).await.unwrap().expired_nodes,
        0
    );
    let snapshot = views.snapshot("Ada", false, now).await.unwrap();
    assert_eq!(
        (
            snapshot.active_leases,
            snapshot.solving_count,
            snapshot.verifying_count,
            snapshot.remaining_leases
        ),
        (4, 2, 2, 0)
    );
    for (job, slot) in [(&a, "1"), (&b, "2")] {
        let id = job["job_id"].as_str().unwrap();
        assert_eq!(job["can_release_after_submit"], true);
        assert_eq!(job["quota_occupied"], true);
        assert_eq!(job["release_action"]["arguments"], release(id));
        assert_locked(&r, slot, now).await;
        assert!(
            matches!(r.repo.claim_node(&claim("7","Ada",slot,now),&|_|true).await,Err(DataError::Conflict(m)) if m.starts_with("INSTANCE_BUSY"))
        );
        for wrong in [prover_session("Bob", slot), prover_session("Ada", "3")] {
            let result = mcp_call_tool(&s, &wrong, "manage_lease", release(id), now).await;
            assert_eq!(result["error"]["code"], -32003);
        }
        let ada = prover_session("Ada", slot);
        let (one, two) = tokio::join!(
            mcp_call_tool(&s, &ada, "manage_lease", release(id), now),
            mcp_call_tool(&s, &ada, "manage_lease", release(id), now + 1.)
        );
        let released = assert_tool_ok_json(&one);
        assert_eq!(released, assert_tool_ok_json(&two));
        assert_eq!(released["quota_occupied"], false);
        assert_eq!(released["verification_locked"], true);
        assert_eq!(released["quota_released_early"], true);
        let read = assert_tool_ok_json(
            &mcp_call_tool(
                &s,
                &ada,
                "get_verification_job",
                json!({"job_id":id}),
                now + 2.,
            )
            .await,
        );
        assert_eq!(read["can_release_after_submit"], false);
        assert_eq!(read["quota_occupied"], false);
        assert_locked(&r, slot, now + 3.).await;
    }
    let free = views.snapshot("Ada", true, now + 4.).await.unwrap();
    assert_eq!(
        (
            free.active_leases,
            free.verifying_count,
            free.remaining_leases
        ),
        (2, 2, 2)
    );
    assert!(free.agents[..2].iter().all(|a| a.node_id.is_none()));
    let (x, y, z) = (
        claim("5", "Ada", "1", now + 5.),
        claim("6", "Ada", "2", now + 5.),
        claim("7", "Ada", "5", now + 5.),
    );
    let (one, two) = tokio::join!(
        r.repo.claim_node(&x, &|_| true),
        r.repo.claim_node(&y, &|_| true)
    );
    one.unwrap();
    two.unwrap();
    assert!(
        matches!(r.repo.claim_node(&z,&|_|true).await,Err(DataError::Conflict(m)) if m.starts_with("LEASE_LIMIT_REACHED"))
    );
    r.api.set_completed("passed", true, None);
    let restarted =
        ExternalVerifierBridge::new(PgRepositories::new(r.pool.clone()), Arc::new(r.api.clone()));
    assert_eq!(restarted.reconcile_pending_mcp_jobs(now + 10.).await, 2);
    assert_eq!(restarted.reconcile_pending_mcp_jobs(now + 11.).await, 0);
    let verified:i64=sqlx::query_scalar("SELECT count(*) FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
        WHERE n.status='VERIFIED' AND n.contributor=s.agent_id AND s.member_key='Ada' AND s.outcome='VERIFIED'").fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(verified, 2);
    let after = views.snapshot("Ada", true, now + 12.).await.unwrap();
    assert_eq!(
        (
            after.active_leases,
            after.verifying_count,
            after.remaining_leases
        ),
        (4, 0, 0)
    );
    assert!(r
        .repo
        .claim_node(&claim("1", "Bob", "1", now + 12.), &|_| true)
        .await
        .is_err());
    r.finish().await;
}

#[tokio::test]
async fn rejected_enqueue_lost_ack_read_only_lookup_and_disabled_entry() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let before = r.lease_activity("n").await;
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    let args = mcp_submit_args("n", "Ada:1", "by trivial", Some(1), Some("final"));
    r.api.reject_enqueue.store(true, Ordering::SeqCst);
    assert_tool_error_text(&mcp_call_tool(&s, &ada, "submit_proof", args.clone(), T0 + 1.).await);
    assert_eq!(r.job_count_for_node("n").await, 0);
    assert_eq!(r.lease_activity("n").await, before);
    r.api.reject_enqueue.store(false, Ordering::SeqCst);
    r.api.lost_ack.store(true, Ordering::SeqCst);
    assert_tool_error_text(&mcp_call_tool(&s, &ada, "submit_proof", args.clone(), T0 + 2.).await);
    let query =
        json!({"operation":"submit_proof","submission_id":"final","node_id":"n","lease_epoch":1});
    let queued = assert_tool_ok_json(
        &mcp_call_tool(&s, &ada, "get_verification_job", query.clone(), T0 + 3.).await,
    );
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["quota_occupied"], true);
    assert_eq!(queued["can_release_after_submit"], false);
    let id = queued["job_id"].as_str().unwrap();
    assert!(assert_tool_error_text(
        &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 4.).await
    )
    .contains("get_verification_job"));
    assert_locked(&r, "n", T0 + 90.).await;
    r.api.lost_ack.store(false, Ordering::SeqCst);
    let accepted =
        assert_tool_ok_json(&mcp_call_tool(&s, &ada, "submit_proof", args, T0 + 91.).await);
    assert_eq!(accepted["can_release_after_submit"], true);
    assert_eq!(r.api.enqueue_count(), 1);
    let disabled = service(&r, false);
    let waiting = assert_tool_ok_json(
        &mcp_call_tool(&disabled, &ada, "get_verification_job", query, T0 + 92.).await,
    );
    assert_eq!(waiting["can_release_after_submit"], false);
    assert_eq!(waiting["quota_occupied"], true);
    assert_tool_error_text(
        &mcp_call_tool(&disabled, &ada, "manage_lease", release(id), T0 + 93.).await,
    );
    r.api.set_completed("failed", false, Some("proof_rejected"));
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 94.).await, 1);
    r.claim("n", "Bob:1", "Bob", T0 + 95., 60.).await;
    r.finish().await;
}

#[tokio::test]
async fn simultaneous_release_and_duplicate_receipts_close_once_and_fence_reuse() {
    let Some(r) = rig_with_connections(5).await else {
        return;
    };
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    for i in 0..8 {
        let node = format!("race-{i}");
        let (id, deadline) = queued_proof(&r, &node).await;
        let job = r.repo.get_external_job(&id).await.unwrap().unwrap();
        let mut forged = commit_req_for_job(&job, T0 + 2.);
        assert!(matches!(
            r.repo.commit_verified_proof(&forged).await,
            Err(DataError::Conflict(_))
        ));
        forged.request_digest = Some("bad".into());
        assert!(matches!(
            r.repo
                .commit_verified_proof_and_complete_job(&forged, &id, "final", None, T0 + 2.)
                .await,
            Err(DataError::Conflict(_))
        ));
        let rejected = i % 2 == 1;
        if rejected {
            r.api.set_completed("failed", false, Some("proof_rejected"));
        }
        let now = deadline + 100.;
        let race = async {
            tokio::join!(
                mcp_call_tool(&s, &ada, "manage_lease", release(&id), now),
                r.bridge.poll_mcp_job(&id, now),
                r.bridge.poll_mcp_job(&id, now),
                r.repo
                    .release_after_submit("Ada", Some("Ada:1"), None, &id, now)
            )
        };
        let (reply, a, b, other) = tokio::time::timeout(Duration::from_secs(5), race)
            .await
            .unwrap();
        assert_eq!(assert_tool_ok_json(&reply)["quota_occupied"], false);
        other.unwrap();
        assert_eq!(
            a.unwrap().unwrap().result_json,
            b.unwrap().unwrap().result_json
        );
        let row:(String,String,i64,i64,i64)=sqlx::query_as(
            "SELECT n.status,s.outcome,
                (SELECT count(*) FROM verifications WHERE node_id=$1 AND counts_toward_job_outcome=1),
                (SELECT count(*) FROM submission_receipts WHERE node_id=$1),
                (SELECT count(*) FROM proof_quota WHERE node_id=$1)
             FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE n.node_id=$1 AND n.verifying_job_id IS NULL")
            .bind(&node).fetch_one(r.pool.pool()).await.unwrap();
        if rejected {
            assert_eq!(row, ("OPEN".into(), "FAILED".into(), 1, 0, 0));
            r.claim(&node, "Ada:1", "Ada", now + 1., 60.).await;
            assert_tool_ok_json(
                &mcp_call_tool(&s, &ada, "manage_lease", release(&id), now + 2.).await,
            );
            let current = r
                .repo
                .get_lease_status(&node, None, now + 2.)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((current.status, current.lease_epoch), ("LEASED".into(), 2));
        } else {
            assert_eq!(row, ("VERIFIED".into(), "VERIFIED".into(), 1, 1, 0));
        }
    }
    r.finish().await;
}

#[tokio::test]
async fn draft_excluded_and_exhausted_or_timeout_reopens_without_math_failure() {
    let Some(r) = rig().await else { return };
    let s = service(&r, true);
    r.task("t").await;
    let ada = prover_session("Ada", "1");
    for node in ["timeout", "exhausted"] {
        r.open_node("t", node).await;
        r.claim(node, "Ada:1", "Ada", T0, 60.).await;
        let draft = assert_tool_ok_json(
            &mcp_call_tool(
                &s,
                &ada,
                "submit_proof",
                json!({"node_id":node,"proof_body":"by trivial","mode":"draft"}),
                T0 + 0.5,
            )
            .await,
        );
        assert!(draft.get("release_action").is_none());
        let id = draft["job_id"].as_str().unwrap();
        assert_tool_error_text(
            &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 0.6).await,
        );
        r.settle_job(id, r#"{"ok":true}"#, T0 + 0.7).await;
        let job = final_job(&s, node, "1").await;
        if node == "exhausted" {
            let id = job["job_id"].as_str().unwrap();
            assert_tool_ok_json(
                &mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 2.).await,
            );
            *r.api.poll_result.lock().unwrap() = TrustedJobStatus::Exhausted;
        } else {
            r.api.set_completed("infra_fault", false, Some("timeout"));
        }
        assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 3.).await, 1);
        let run: (String, i32, String) = sqlx::query_as(
            "SELECT v.execution_class,v.counts_toward_job_outcome,s.outcome
             FROM verifications v JOIN contribution_sessions s USING(node_id,lease_epoch)
             WHERE v.node_id=$1 AND v.tier='L1'",
        )
        .bind(node)
        .fetch_one(r.pool.pool())
        .await
        .unwrap();
        assert_eq!(
            run,
            (
                if node == "timeout" {
                    "TRANSPORT"
                } else {
                    "ENV_FAULT"
                }
                .into(),
                0,
                "RELEASED".into()
            )
        );
        r.claim(node, "Bob:1", "Bob", T0 + 4., 60.).await;
    }
    r.finish().await;
}

#[tokio::test]
async fn disconnected_instance_implicit_final_retains_session_and_can_settle_with_gate_off() {
    use pm_data::AccountAdminRepository;
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id,session_hash,last_seen_at) VALUES ('Ada',1,'Ada:1','fixture',1700500000)")
        .execute(r.pool.pool()).await.unwrap();
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let mut ada = prover_session("Ada", "1");
    ada.instance_session = Some("fixture".into());
    ada.auth.instance_enabled = Some(true);
    let s = service(&r, true);
    let job = assert_tool_ok_json(
        &mcp_call_tool(
            &s,
            &ada,
            "submit_proof",
            mcp_submit_args("n", "Ada:1", "by trivial", None, None),
            T0 + 1.,
        )
        .await,
    );
    let id = job["job_id"].as_str().unwrap();
    let mut wrong = ada.clone();
    wrong.instance_session = Some("different".into());
    assert_eq!(
        mcp_call_tool(&s, &wrong, "manage_lease", release(id), T0 + 2.).await["error"]["code"],
        -32003
    );
    assert_tool_ok_json(&mcp_call_tool(&s, &ada, "manage_lease", release(id), T0 + 3.).await);
    r.repo.prover_pulse("fixture", true, T0 + 4.).await.unwrap();
    r.api.set_completed("passed", true, None);
    let disabled = service(&r, false);
    let mut human = prover_session("Ada", "1");
    human.auth.agent_id = None;
    let reply = disabled
        .get_verification_job_http(&human, id, T0 + 9000.)
        .await
        .unwrap();
    assert_eq!(reply["result"]["verified"], true);
    assert_eq!(reply["quota_released_early"], true);
    let author:(String,String,String)=sqlx::query_as(
        "SELECT n.contributor,s.member_key,s.outcome FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch) WHERE n.node_id='n'")
        .fetch_one(r.pool.pool()).await.unwrap();
    assert_eq!(author, ("Ada:1".into(), "Ada".into(), "VERIFIED".into()));
    r.finish().await;
}

#[tokio::test]
async fn competing_finals_and_ordinary_writes_cannot_replace_the_lock() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    r.open_node("t", "n").await;
    r.claim("n", "Ada:1", "Ada", T0, 60.).await;
    let s = service(&r, true);
    let ada = prover_session("Ada", "1");
    let one = mcp_submit_args("n", "Ada:1", "by trivial", Some(1), Some("first"));
    let two = mcp_submit_args("n", "Ada:1", "by decide", Some(1), Some("second"));
    let (a, b) = tokio::join!(
        mcp_call_tool(&s, &ada, "submit_proof", one, T0 + 1.),
        mcp_call_tool(&s, &ada, "submit_proof", two, T0 + 1.)
    );
    let (winner, loser) = if a["result"]["isError"] == false {
        (a, b)
    } else {
        (b, a)
    };
    let job = assert_tool_ok_json(&winner);
    assert_tool_error_text(&loser);
    assert_eq!(r.api.enqueue_count(), 1);
    assert_eq!(r.job_count_for_node("n").await, 1);
    assert_tool_error_text(
        &mcp_call_tool(
            &s,
            &ada,
            "save_checkpoint",
            json!({"node_id":"n","release":true}),
            T0 + 2.,
        )
        .await,
    );
    assert_tool_error_text(
        &mcp_call_tool(
            &s,
            &ada,
            "manage_lease",
            json!({"action":"renew","node_id":"n"}),
            T0 + 2.,
        )
        .await,
    );
    let status = assert_tool_ok_json(
        &mcp_call_tool(
            &s,
            &ada,
            "manage_lease",
            json!({"action":"status","node_id":"n"}),
            T0 + 3.,
        )
        .await,
    );
    assert_eq!(status["status"], "VERIFYING");
    assert_eq!(status["verification"]["job_id"], job["job_id"]);
    let list = assert_tool_ok_json(
        &mcp_call_tool(&s, &ada, "manage_lease", json!({"action":"list"}), T0 + 3.).await,
    );
    assert_eq!(list["verifying_jobs"][0]["can_release_after_submit"], true);
    assert_eq!(list["leases"], json!([]));
    r.api.set_completed("passed", true, None);
    assert_eq!(r.bridge.reconcile_pending_mcp_jobs(T0 + 7200.).await, 1);
    let snapshot = ProverInstanceService::new(r.repo.clone(), 4)
        .snapshot("Ada", false, T0 + 7201.)
        .await
        .unwrap();
    assert_eq!(
        (
            snapshot.solving_count,
            snapshot.verifying_count,
            snapshot.remaining_leases
        ),
        (0, 0, 4)
    );
    r.finish().await;
}

#[tokio::test]
async fn delayed_explicit_lookup_cannot_convert_an_expired_slot_to_verifying() {
    let Some(r) = rig().await else { return };
    r.task("t").await;
    for node in ["old", "new"] {
        r.open_node("t", node).await;
    }
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id) VALUES ('Ada',1,'Ada:1')")
        .execute(r.pool.pool())
        .await
        .unwrap();
    let old = r.claim("old", "Ada:1", "Ada", T0, 60.).await;

    // Exhaust the submitting connection pool during the first (replay) lookup.
    // Claims use a separate pool against the same schema, like a second Host.
    let dsn = std::env::var("PROOFMESH_DATABASE_URL").unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(&dsn).with_schema(&r.cleanup.schema)
    })
    .await
    .unwrap();
    let held = pool.pool().acquire().await.unwrap();
    let bridge =
        ExternalVerifierBridge::new(PgRepositories::new(pool.clone()), Arc::new(r.api.clone()));
    let input = mcp_dispatch_input(
        "old",
        "by trivial",
        "Ada:1",
        "Ada",
        Some(old.lease_epoch),
        Some("final"),
        true,
        old.lease_expires_at - 0.05,
    );
    let reuse = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut next = claim("new", "Ada", "1", old.lease_expires_at + 0.05);
        next.max_active_leases_per_member = Some(1);
        r.repo.claim_node(&next, &|_| false).await.unwrap();
        drop(held);
    };
    let (result, ()) = tokio::join!(biased; bridge.dispatch_mcp_proof(input), reuse);
    assert!(matches!(result, Err(DomainError::Conflict(_))));
    assert_eq!(r.api.enqueue_count(), 0);
    assert_eq!(r.job_count_for_node("old").await, 0);
    let active: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM proof_quota WHERE NOT released AND quota_until > $1",
    )
    .bind(old.lease_expires_at + 0.05)
    .fetch_all(r.pool.pool())
    .await
    .unwrap();
    assert_eq!(active, ["new"]);
    pool.close().await;
    r.finish().await;
}
