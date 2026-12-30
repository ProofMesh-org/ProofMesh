//! Phase 4 PostgreSQL 16 integration tests for `SchemaMigrationRepository` and
//! `AccountAdminRepository` against the canonical Rust-bootstrapped schema.

mod auto_provision;
#[path = "../common/bootstrap.rs"]
mod bootstrap;
mod github_cas;
mod lock_order;
mod member_admin;
mod notice_generation;
#[path = "../common/test_schema.rs"]
mod test_schema;

use auto_provision::check_auto_provision_edge_cases;
use member_admin::{check_github_admin_view, check_quarantine_multi_pat_and_member_hint};
use pm_data::{
    AccountAdminRepository, ClusterRepository, DataError, PgPoolConfig, PgPoolHandle,
    PgRepositories, SchemaMigrationRepository,
};
use pm_domain::*;
use std::{env, time::Duration};

async fn exercise_account_admin(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let repo = PgRepositories::new(pool.clone());

    // 1. Schema migrations table was populated by the embedded migration bundle
    let migrations = repo.list_recorded_migrations().await.unwrap();
    assert!(
        migrations
            .iter()
            .any(|m| m.version == SCHEMA_MIGRATION_BASELINE_VERSION
                && m.name == SCHEMA_MIGRATION_BASELINE_NAME),
        "baseline migration row must be present"
    );
    assert!(
        migrations
            .iter()
            .any(|m| m.version == 1 && !m.checksum.is_empty()),
        "ordered migration 1 with SHA-256 checksum must be present"
    );

    // 2. Maintenance toggle round-trips with ClusterRepository::maintenance()
    let m = repo.set_maintenance(true, 1234.5).await.unwrap();
    assert!(m.enabled);
    assert_eq!(repo.maintenance().await.unwrap(), m);
    let m_off = repo.set_maintenance(false, 1235.5).await.unwrap();
    assert!(!m_off.enabled);

    // 3. Prover instances lifecycle (auto-slot 1, scale to 2, attach, pulse, revoke)
    let raw = repo
        .prover_snapshot_raw("Ada", "Ada:prover-1-0001", true, 2000.0)
        .await
        .unwrap();
    assert_eq!(raw.instances.len(), 1);
    assert_eq!(raw.instances[0].slot, 1);

    repo.prover_configure(
        "Ada",
        &ProverConfigureCommand::Count(2),
        "Ada:prover-1-0001",
        &["Ada:prover-2-0002".into()],
    )
    .await
    .unwrap();

    let attached_agent = repo
        .prover_attach(
            "Ada",
            "issuer_1",
            1,
            "Ada:prover-1-0001",
            "sess_hash_1",
            2001.0,
        )
        .await
        .unwrap();
    assert_eq!(attached_agent, "Ada:prover-1-0001");

    // Double attach while online rejected with Conflict
    let double_err = repo
        .prover_attach(
            "Ada",
            "issuer_2",
            1,
            "Ada:prover-1-0001",
            "sess_hash_2",
            2010.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(double_err, DataError::Conflict(_)));

    // Pulse active session
    let beat = repo
        .prover_pulse("sess_hash_1", false, 2020.0)
        .await
        .unwrap();
    assert!(!beat.stop);
    assert!(beat.enabled);

    // Revoke with CAS on session_hash
    assert!(matches!(
        repo.prover_revoke("Ada", &attached_agent, "wrong_hash", 2025.0)
            .await
            .unwrap_err(),
        DataError::Conflict(_)
    ));
    repo.prover_revoke("Ada", &attached_agent, "sess_hash_1", 2026.0)
        .await
        .unwrap();

    // 4. Personal Access Tokens (create, list, promote trust, revoke cascade)
    let created_pat = repo
        .create_member_token(
            &InsertPatParams {
                token_id: "pat_0001".into(),
                token_hash: "tok_hash_0001".into(),
                token_hint: "pmt_00…0001".into(),
                member_id: "Euler_PG".into(),
                role: "planner".into(),
                roles: vec!["draft_verifier".into(), "planner".into()],
                label: "ci-runner".into(),
                created_by: "Euler_PG".into(),
                created_at: 2110.0,
                expires_at: Some(5000.0),
            },
            PAT_MAX_ACTIVE_PER_MEMBER,
        )
        .await
        .unwrap();
    assert!(created_pat.active);
    assert_eq!(created_pat.label, "ci-runner");
    assert_eq!(created_pat.roles, vec!["draft_verifier", "planner"]);

    let own_list = repo
        .list_member_tokens_for_member("euler_pg", 2115.0)
        .await
        .unwrap();
    assert_eq!(own_list.len(), 1);
    assert_eq!(own_list[0].token_id, "pat_0001");

    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
           VALUES (9876,'euler-gh','Euler_PG','["planner","draft_verifier"]',2100)"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let promoted = repo
        .set_member_token_trusted("pat_0001", true, 2120.0)
        .await
        .unwrap();
    assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);
    assert_eq!(
        promoted.participant_worker_id.as_deref(),
        Some("draft-tok_hash_000")
    );
    let demoted_count = repo
        .demote_tokens_by_participant_worker_id("draft-tok_hash_000", 2120.5)
        .await
        .unwrap();
    assert_eq!(demoted_count, 1);
    let after_quarantine = repo
        .get_member_token("pat_0001", 2120.5)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_quarantine.roles, vec!["draft_verifier", "planner"]);
    // Re-promote and manually demote to confirm normal admin toggle still works.
    let re_promoted = repo
        .set_member_token_trusted("pat_0001", true, 2121.0)
        .await
        .unwrap();
    assert_eq!(re_promoted.roles, vec!["planner", "trusted_verifier"]);
    let demoted = repo
        .set_member_token_trusted("pat_0001", false, 2121.5)
        .await
        .unwrap();
    assert_eq!(demoted.roles, vec!["draft_verifier", "planner"]);
    assert_eq!(
        demoted.participant_worker_id,
        promoted.participant_worker_id
    );

    sqlx::raw_sql(
        "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
         VALUES ('revoke-task', 'Example', 'True', '[]', 'mock');
         INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
         VALUES ('revoke-node', 'revoke-task', 'True', '[]', 'LEASED', 'Euler_PG:agent', 2500);
         INSERT INTO contribution_sessions(task_id, node_id, agent_id, member_key, started_at, last_activity_at)
         VALUES ('revoke-task', 'revoke-node', 'Euler_PG:agent', 'Euler_PG', 2100, 2120);",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Non-owner cannot revoke another member's PAT
    assert!(matches!(
        repo.revoke_own_member_token("SomeoneElse", "pat_0001", 2125.0)
            .await
            .unwrap_err(),
        DataError::NotFound(_)
    ));

    let revoked_tok = repo
        .revoke_own_member_token("Euler_PG", "pat_0001", 2130.0)
        .await
        .unwrap();
    assert!(!revoked_tok.active);

    assert_eq!(
        sqlx::query_as::<_, (String, Option<String>, Option<f64>)>(
            "SELECT status, claimed_by, lease_expires_at FROM nodes WHERE node_id = 'revoke-node'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        ("OPEN".into(), None, None)
    );
    assert_eq!(sqlx::query_as::<_, (String, f64, f64)>(
        "SELECT outcome, ended_at, active_seconds FROM contribution_sessions WHERE task_id = 'revoke-task'",
    ).fetch_one(pool.pool()).await.unwrap(), ("REVOKED".into(), 2130.0, 20.0));
    repo.revoke_member_token("pat_0001", 2140.0).await.unwrap();

    // 5. GitHub OAuth flow (single-use), atomic first-login auto-provision, & logout
    repo.create_github_flow("state_h1", "verifier_pkce_1", 2200.0, 2800.0)
        .await
        .unwrap();
    assert_eq!(
        repo.consume_github_flow("state_h1", 2210.0)
            .await
            .unwrap()
            .as_deref(),
        Some("verifier_pkce_1")
    );
    assert!(repo
        .consume_github_flow("state_h1", 2211.0)
        .await
        .unwrap()
        .is_none());

    repo.create_github_session("gh_sess_1", 99, "euler-gh", &[], true, 2220.0, 5000.0)
        .await
        .unwrap();
    let provisioned: (String, String) =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = 99")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(provisioned.0, "euler-gh");
    assert_eq!(provisioned.1, r#"["draft_verifier","prover"]"#);
    assert!(repo.delete_github_session("gh_sess_1").await.unwrap());
    assert!(!repo.delete_github_session("gh_sess_1").await.unwrap());

    // 6. Global notice publish (idempotent) + revoke
    let notice = repo
        .publish_global_notice(&PublishNoticeDbParams {
            publisher: "admin".into(),
            request_key: "pg-rk-1".into(),
            body: "Maintenance soon".into(),
            audience: "human".into(),
            level: "info".into(),
            public: true,
            action: "inform".into(),
            task_id: None,
            starts_at: Some(2300.0),
            expires_at: None,
            deadline: None,
            now: 2300.0,
        })
        .await
        .unwrap();
    let notice_dup = repo
        .publish_global_notice(&PublishNoticeDbParams {
            publisher: "admin".into(),
            request_key: "pg-rk-1".into(),
            body: "Maintenance soon".into(),
            audience: "human".into(),
            level: "info".into(),
            public: true,
            action: "inform".into(),
            task_id: None,
            starts_at: Some(2300.0),
            expires_at: None,
            deadline: None,
            now: 2305.0,
        })
        .await
        .unwrap();
    assert_eq!(notice.id, notice_dup.id);
    assert_eq!(
        repo.revoke_global_notice(notice.id, "admin", 2310.0)
            .await
            .unwrap(),
        notice.id
    );

    check_auto_provision_edge_cases(&pool, &repo).await;
    check_quarantine_multi_pat_and_member_hint(&pool, &repo).await;
    lock_order::check_membership_lock_order(&pool, &repo).await;
    github_cas::check_github_cas_and_last_admin(&pool, &repo).await;
    check_github_admin_view(&pool, &repo).await;
    pool.close().await;
}

#[tokio::test]
async fn postgres_phase4_account_admin_contract() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping Phase 4 PostgreSQL contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_phase4").await;
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let schema_name = config.schema.clone().unwrap();
            exercise_account_admin(config).await;
            eprintln!("Verified Phase 4 PostgreSQL 16 contract against schema {schema_name}");
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

// Keep direct tests at the crate root so their libtest names stay unchanged.
include!("notice_replay.rs");
