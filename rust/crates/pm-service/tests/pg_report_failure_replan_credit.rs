//! End-to-end PostgreSQL 16 verification that `report_failure(STATEMENT_FALSE)` writes
//! `contribution_sessions.outcome = 'FAILED_FALSE'`, corroborates across two model families
//! into `NEEDS_REPLAN`, and credits `live/contribution.rs` `useful_replan_triggers` once
//! the node is replanned (`version > node_version`).

use pm_data::{
    NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories, PgSystemRepository,
    PlannerWriteRepository,
};
use pm_domain::{
    ClaimNodeRequest, PlannerActor, ReportFailureRequest, RuntimeEndpoints, RuntimeInfo,
    HOST_VERSION, SERVICE_NAME,
};
use pm_service::{
    auth::{AuthContext, StaticTokenConfig},
    live::{tiers::TierConfig, LiveService},
};
use serde_json::json;
use std::collections::BTreeSet;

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
    let schema = format!("pm_replan_credit_{}", hex::encode(nonce));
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

async fn claim(
    repo: &PgRepositories,
    node_id: &str,
    member: &str,
    model_family: &str,
    now: f64,
) -> pm_domain::ClaimedNodeLease {
    repo.claim_node(
        &ClaimNodeRequest {
            node_id: node_id.into(),
            agent_id: format!("{member}:1"),
            member_key: member.into(),
            model_id: format!("{model_family}-pro"),
            allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
            model_family: model_family.into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            available_minutes: None,
            max_verify_attempts: None,
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now,
            force_takeover: false,
            planner_override: false,
            max_active_leases_per_member: None,
        },
        &|_| false,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn failed_false_sessions_credit_useful_replan_triggers_after_replan() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','leaf_false','OPEN','False','[]'),
                  ('t1','leaf_stuck','OPEN','True','[]'),
                  ('t1','leaf_count','OPEN','False','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let repo = PgRepositories::new(pool.clone());

    // Two distinct model families report STATEMENT_FALSE -> corroborated NEEDS_REPLAN.
    let l1 = claim(&repo, "leaf_false", "Ada", "claude", 1_700_000_100.0).await;
    let out1 = repo
        .report_failure(&ReportFailureRequest {
            node_id: "leaf_false".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            model_family: "claude".into(),
            lease_epoch: Some(l1.lease_epoch),
            expected_version: Some(1),
            failure_class: "STATEMENT_FALSE".into(),
            count_counterexample: None,
            strategy_fingerprint: "cex-1".into(),
            tried_approach: "found counterexample".into(),
            lean_error_digest: "cex".into(),
            verifiable_fact: "fails at 0".into(),
            recommended_action: "replan".into(),
            compiler_fact: String::new(),
            compiler_digest: String::new(),
            input_tokens: 100,
            output_tokens: 50,
            total_tokens: 150,
            release: true,
            submission_id: None,
            request_digest: None,
            now: 1_700_000_110.0,
        })
        .await
        .unwrap();
    assert_eq!(out1.status, "OPEN");

    let l2 = claim(&repo, "leaf_false", "Bo", "gpt", 1_700_000_120.0).await;
    let out2 = repo
        .report_failure(&ReportFailureRequest {
            node_id: "leaf_false".into(),
            agent_id: "Bo:1".into(),
            member_key: "Bo".into(),
            model_family: "gpt".into(),
            lease_epoch: Some(l2.lease_epoch),
            expected_version: Some(1),
            failure_class: "STATEMENT_FALSE".into(),
            count_counterexample: None,
            strategy_fingerprint: "cex-2".into(),
            tried_approach: "confirmed counterexample".into(),
            lean_error_digest: "cex".into(),
            verifiable_fact: "fails at 0".into(),
            recommended_action: "replan".into(),
            compiler_fact: String::new(),
            compiler_digest: String::new(),
            input_tokens: 100,
            output_tokens: 50,
            total_tokens: 150,
            release: true,
            submission_id: None,
            request_digest: None,
            now: 1_700_000_130.0,
        })
        .await
        .unwrap();
    assert_eq!(out2.status, "NEEDS_REPLAN");

    // Control: LOCAL_STUCK closes with outcome='FAILED' and must NOT earn useful_replan_triggers.
    let l3 = claim(&repo, "leaf_stuck", "Cy", "gemini", 1_700_000_140.0).await;
    let out3 = repo
        .report_failure(&ReportFailureRequest {
            node_id: "leaf_stuck".into(),
            agent_id: "Cy:1".into(),
            member_key: "Cy".into(),
            model_family: "gemini".into(),
            lease_epoch: Some(l3.lease_epoch),
            expected_version: Some(1),
            failure_class: "LOCAL_STUCK".into(),
            count_counterexample: None,
            strategy_fingerprint: "stuck-1".into(),
            tried_approach: "tactic stuck".into(),
            lean_error_digest: "timeout".into(),
            verifiable_fact: String::new(),
            recommended_action: "retry".into(),
            compiler_fact: String::new(),
            compiler_digest: String::new(),
            input_tokens: 50,
            output_tokens: 25,
            total_tokens: 75,
            release: true,
            submission_id: None,
            request_digest: None,
            now: 1_700_000_150.0,
        })
        .await
        .unwrap();
    assert_eq!(out3.status, "OPEN");

    // Fay reports twice on the same version. Only the confirmed lease may
    // contribute when a later replan bumps the version.
    let planner = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    let mut now = 1_700_000_151.0;
    for (member, decision) in [
        ("Dee", Some(false)),
        ("Eve", None),
        ("Fay", Some(false)),
        ("Fay", Some(true)),
    ] {
        let lease = claim(&repo, "leaf_count", member, "gpt", now).await;
        let report = repo
            .report_failure(&ReportFailureRequest {
                node_id: "leaf_count".into(),
                agent_id: format!("{member}:1"),
                member_key: member.into(),
                model_family: "gpt".into(),
                lease_epoch: Some(lease.lease_epoch),
                failure_class: "STATEMENT_FALSE".into(),
                count_counterexample: Some(pm_domain::CountCounterexampleInput {
                    instance: "{0,1}".into(),
                    reproduction: "count ordered distinct pairs".into(),
                    lhs_lower_bound: 2,
                    rhs_upper_bound: 1,
                }),
                release: true,
                now: now + 0.5,
                ..Default::default()
            })
            .await
            .unwrap();
        if let Some(confirm) = decision {
            repo.review_count_counterexample(
                &planner,
                &pm_domain::ReviewCountCounterexampleRequest {
                    node_id: "leaf_count".into(),
                    failure_id: report.failure_id,
                    confirm,
                    review_note: "reviewed locally".into(),
                    now: now + 1.0,
                },
            )
            .await
            .unwrap();
        }
        now += 2.0;
    }
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id='leaf_count' ORDER BY lease_epoch",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(sessions, ["FAILED", "FAILED", "FAILED", "FAILED_FALSE"]);

    let system = PgSystemRepository::new(
        pool.clone(),
        RuntimeInfo {
            service: SERVICE_NAME.to_string(),
            version: HOST_VERSION.to_string(),
            api_mode: "headless".into(),
            database_backend: "postgresql".into(),
            backend: "lean".into(),
            verifier_mode: "remote".into(),
            public_dashboard: true,
            auth_required: true,
            github_login: false,
            endpoints: RuntimeEndpoints::default(),
        },
    );
    let live = LiveService::new(
        repo.clone(),
        system,
        &StaticTokenConfig::default(),
        TierConfig::default(),
    );
    let auth = AuthContext {
        member_id: Some("owner".into()),
        primary_role: Some("admin".into()),
        roles: BTreeSet::from(["admin".into(), "planner".into(), "prover".into()]),
        ..Default::default()
    };

    // Before replan, version == node_version (1), so useful_replan_triggers is 0.
    let before = live
        .cluster_live(&auth, 1_700_000_160.0, false, None, 180.0)
        .await
        .unwrap();
    assert_eq!(
        before.payload["outcomes"]["useful_replan_triggers"],
        json!(0)
    );

    // Replan all three nodes (bumping version 1 -> 2).
    for node_id in ["leaf_false", "leaf_stuck", "leaf_count"] {
        let replanned = repo
            .replan_node(
                &planner,
                &pm_domain::ResetNodeReplanRequest {
                    node_id: node_id.into(),
                    now: 1_700_000_170.0,
                },
            )
            .await
            .unwrap();
        assert_eq!(replanned.version, 2);
        assert_eq!(replanned.status, "OPEN");
    }

    // Both ordinary votes and the confirmed count report earn a trigger.
    let after = live
        .cluster_live(&auth, 1_700_000_180.0, false, None, 180.0)
        .await
        .unwrap();
    assert_eq!(
        after.payload["outcomes"]["useful_replan_triggers"],
        json!(3)
    );

    let members = after.payload["leaderboards"]["members"]
        .as_array()
        .expect("members leaderboard array");
    let trigger_for = |name: &str| {
        members
            .iter()
            .find(|m| m["member"] == name)
            .and_then(|m| m["useful_replan_triggers"].as_u64())
            .unwrap_or(0)
    };
    assert_eq!(trigger_for("Ada"), 1);
    assert_eq!(trigger_for("Bo"), 1);
    assert_eq!(trigger_for("Cy"), 0);
    assert_eq!(trigger_for("Dee"), 0);
    assert_eq!(trigger_for("Eve"), 0);
    assert_eq!(trigger_for("Fay"), 1);

    pool.close().await;
    cleanup.finish().await;
}
