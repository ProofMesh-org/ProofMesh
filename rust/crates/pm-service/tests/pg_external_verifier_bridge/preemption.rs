//! Exercise the MCP tier resolver and real final-proof reservation together.
use super::*;
use pm_service::live::{tiers::TierConfig, LiveService};

async fn catalog(r: &BridgeRig) -> TierConfig {
    let snapshot = r
        .repo
        .init_model_tiers(&[], &Default::default())
        .await
        .unwrap();
    TierConfig::new(snapshot)
}

async fn service(r: &BridgeRig) -> McpService<PgRepositories> {
    let live = LiveService::new((), (), &Default::default(), catalog(r).await);
    McpService::new(
        r.repo.clone(),
        McpConfig {
            lease_preemption_enabled: true,
            lease_preemption_hold_threshold_seconds: 10.,
            lease_preemption_grace_seconds: 20.,
            lease_preemption_claim_window_seconds: 30.,
            model_tiers: live.model_tier_catalog(),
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
    let s = service(&r).await;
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
    let tiers = TierConfig {
        member_tier_overrides: [("Bob".into(), vec![(HIGH.into(), "B".into())])].into(),
        ..catalog(&r).await
    };
    let live = LiveService::new((), (), &Default::default(), tiers);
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
    let s = service(&r).await;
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
    let s = service(&r).await;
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
