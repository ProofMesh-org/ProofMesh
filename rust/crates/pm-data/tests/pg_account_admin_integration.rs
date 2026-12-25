//! Phase 4 PostgreSQL 16 integration tests for `SchemaMigrationRepository` and
//! `AccountAdminRepository` against the canonical Rust-bootstrapped schema.

#[path = "common/bootstrap.rs"]
mod bootstrap;
#[path = "pg_account_admin_integration/github_cas.rs"]
mod github_cas;
#[path = "pg_account_admin_integration/lock_order.rs"]
mod lock_order;
use pm_data::{
    AccountAdminRepository, ClusterRepository, DataError, PgPoolConfig, PgPoolHandle,
    PgRepositories, SchemaMigrationRepository,
};
use pm_domain::*;
use std::{env, time::Duration};

#[path = "common/test_schema.rs"]
mod test_schema;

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
         VALUES ('revoke-task', 'revoke-node', 'Euler_PG:agent', 'Euler_PG', 2100, 2120);
         INSERT INTO exploration_settings(task_id, max_active, draft_limit) VALUES ('revoke-task', 1, 1);
         INSERT INTO explorations(work_id, task_id, node_id, version, direction, delegated_by, planner_agent,
                                  operations, minutes, token_budget, status, epoch, created_at)
         VALUES (100, 'revoke-task', 'revoke-node', 1, 'example', 'host', 'host', '[]', 30, 1000, 'LEASED', 2, 2100),
                (101, 'revoke-task', 'revoke-node', 1, 'example', 'host', 'host', '[]', 30, 1000, 'LEASED', 3, 2100);
         INSERT INTO exploration_grants(credential, work_id, epoch, operator, parent_credential, handoff_until)
         VALUES ('fixture-current', 100, 2, 'Euler_PG', 'tok_hash_0001', 2500),
                ('fixture-old', 101, 2, 'Euler_PG', 'tok_hash_0001', 2500);",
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
    assert_eq!(sqlx::query_as::<_, (String, f64)>(
        "SELECT w.status, g.handoff_until FROM explorations w JOIN exploration_grants g USING(work_id) ORDER BY w.work_id",
    ).fetch_all(pool.pool()).await.unwrap(), vec![("OPEN".into(), 2130.0), ("LEASED".into(), 2130.0)]);
    repo.revoke_member_token("pat_0001", 2140.0).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM exploration_events WHERE kind = 'revoked' AND work_id IN (100, 101)",
    ).fetch_one(pool.pool()).await.unwrap(), 1);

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

/// C-046 / DEC-03 Option A: quarantining a worker demotes ALL active
/// `trusted_verifier` PATs for the member AND `github_members.roles` (no
/// multi-PAT `still_has_trusted` bypass), and resolves owners both via
/// pre-revoked PAT hashes and via case-insensitive `member_id_hint`.
async fn check_quarantine_multi_pat_and_member_hint(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    sqlx::query(
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
           VALUES (9877,'multi-quar-gh','MultiQuar','["prover","trusted_verifier"]',4000),
                  (9878,'hint-quar-gh','HintQuar','["prover","trusted_verifier"]',4000)"#,
    )
    .execute(db)
    .await
    .unwrap();
    for (tid, hash, member) in [
        ("pat_q1", "q1hash0000001", "MultiQuar"),
        ("pat_q2", "q2hash0000002", "MultiQuar"),
        ("pat_h_revoked", "h1hash0000001", "HintQuar"),
        ("pat_h_active", "h2hash0000002", "HintQuar"),
    ] {
        repo.create_member_token(
            &InsertPatParams {
                token_id: tid.into(),
                token_hash: hash.into(),
                token_hint: format!("pmt_{tid}"),
                member_id: member.into(),
                role: "prover".into(),
                roles: vec!["prover".into(), "trusted_verifier".into()],
                label: tid.into(),
                created_by: member.into(),
                created_at: 4001.0,
                expires_at: None,
            },
            PAT_MAX_ACTIVE_PER_MEMBER,
        )
        .await
        .unwrap();
    }

    // 1. Multi-PAT bypass eliminated: catching `pat_q1` demotes BOTH `pat_q1` and `pat_q2`
    //    AND strips `trusted_verifier` from `github_members.roles`.
    let demoted = repo
        .demote_tokens_for_quarantined_worker("draft-q1hash000000", None, 4005.0)
        .await
        .unwrap();
    assert_eq!(demoted, 2);
    for tid in ["pat_q1", "pat_q2"] {
        let tok = repo.get_member_token(tid, 4005.0).await.unwrap().unwrap();
        assert!(tok.roles.iter().any(|r| r == "draft_verifier"));
        assert!(!tok.roles.iter().any(|r| r == "trusted_verifier"));
    }
    let multi_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9877")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(multi_roles.contains("draft_verifier"));
    assert!(!multi_roles.contains("trusted_verifier"));

    // 2. Pre-revoking `pat_h_revoked` does not shield `pat_h_active`; both `member_id_hint`
    //    fallback (case-insensitive) and pre-revoked worker_id matching demote member-wide.
    repo.revoke_own_member_token("HintQuar", "pat_h_revoked", 4006.0)
        .await
        .unwrap();
    let demoted_hint = repo
        .demote_tokens_for_quarantined_worker("draft-unmatched000", Some("hintquar"), 4010.0)
        .await
        .unwrap();
    assert_eq!(demoted_hint, 1);
    let after_hint = repo
        .get_member_token("pat_h_active", 4010.0)
        .await
        .unwrap()
        .unwrap();
    assert!(after_hint.roles.iter().any(|r| r == "draft_verifier"));
    assert!(!after_hint.roles.iter().any(|r| r == "trusted_verifier"));
    let hint_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9878")
            .fetch_one(db)
            .await
            .unwrap();
    assert!(hint_roles.contains("draft_verifier"));
    assert!(!hint_roles.contains("trusted_verifier"));

    // Re-promote `pat_h_active` and verify matching via pre-revoked `pat_h_revoked`'s worker_id
    // (without `member_id_hint`) still demotes sibling active `pat_h_active` + `github_members`.
    repo.set_member_token_trusted("pat_h_active", true, 4015.0)
        .await
        .unwrap();
    let demoted_via_revoked = repo
        .demote_tokens_for_quarantined_worker("draft-h1hash000000", None, 4020.0)
        .await
        .unwrap();
    assert_eq!(demoted_via_revoked, 1);
    let after_revoked = repo
        .get_member_token("pat_h_active", 4020.0)
        .await
        .unwrap()
        .unwrap();
    assert!(!after_revoked.roles.iter().any(|r| r == "trusted_verifier"));
}

// #1031: the GitHub admin view lists explicit member columns only (no
// whole-row to_jsonb), so a column added to github_members later is not leaked.
async fn check_github_admin_view(pool: &PgPoolHandle, repo: &PgRepositories) {
    sqlx::query("ALTER TABLE github_members ADD COLUMN internal_note TEXT DEFAULT 'secret'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at) \
         VALUES(1031,'view-gh','ViewMember','[\"prover\"]',10)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let view = repo
        .manage_github(GitHubManagement::List, 5000.0)
        .await
        .unwrap();
    let members = view["members"].as_array().unwrap();
    assert!(!members.is_empty());
    for member in members {
        let mut keys: Vec<&str> = member
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["github_id", "joined_at", "login", "member_id", "roles"]
        );
    }
    let row = members.iter().find(|m| m["github_id"] == 1031).unwrap();
    assert_eq!(row["member_id"], "ViewMember");
    assert_eq!(row["roles"], serde_json::json!(["prover"]));
    sqlx::query("ALTER TABLE github_members DROP COLUMN internal_note")
        .execute(pool.pool())
        .await
        .unwrap();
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

async fn check_auto_provision_edge_cases(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    // Colliding login falls back deterministically to `gh-{github_id}`.
    repo.create_github_session("sess-collide", 9010, "EULER-GH", &[], true, 3000.0, 6000.0)
        .await
        .unwrap();
    let collided: (String, String) =
        sqlx::query_as("SELECT member_id, roles FROM github_members WHERE github_id = 9010")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(collided.0, "gh-9010");
    assert_eq!(collided.1, r#"["draft_verifier","prover"]"#);

    // Invalid / overlong login also falls back to `gh-{github_id}`.
    repo.create_github_session(
        "sess-invalid",
        9011,
        "-bad-login",
        &[],
        true,
        3000.0,
        6000.0,
    )
    .await
    .unwrap();
    let invalid_id: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9011")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(invalid_id, "gh-9011");

    // Reserved static member name also falls back to `gh-{github_id}`.
    repo.create_github_session(
        "sess-reserved",
        9012,
        "ReservedStatic",
        &["reservedstatic".into()],
        true,
        3000.0,
        6000.0,
    )
    .await
    .unwrap();
    let reserved_id: String =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9012")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(reserved_id, "gh-9012");

    // Admin-removed row (`roles = '[]'`) must never be re-enabled by re-login.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (9013, 'removed-gh', 'removed-gh', '[]', 2999.0)",
    )
    .execute(db)
    .await
    .unwrap();
    repo.create_github_session(
        "sess-removed",
        9013,
        "removed-gh",
        &[],
        true,
        3001.0,
        6000.0,
    )
    .await
    .unwrap();
    let removed_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = 9013")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(removed_roles, "[]");

    // Existing custom / demoted roles stay intact on re-login; login handle refreshes.
    sqlx::query(
        "INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
         VALUES (9014, 'old-handle', 'Demoted', '[\"prover\"]', 2999.0)",
    )
    .execute(db)
    .await
    .unwrap();
    repo.create_github_session(
        "sess-demoted",
        9014,
        "new-handle",
        &[],
        true,
        3002.0,
        6000.0,
    )
    .await
    .unwrap();
    let demoted: (String, String, String) =
        sqlx::query_as("SELECT login, member_id, roles FROM github_members WHERE github_id = 9014")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        demoted,
        (
            "new-handle".into(),
            "Demoted".into(),
            r#"["prover"]"#.into()
        )
    );

    // When open_registration is disabled, brand-new GitHub users must NOT be auto-provisioned,
    // while existing members still refresh their login handle.
    repo.create_github_session(
        "sess-closed",
        9015,
        "blocked-gh",
        &[],
        false,
        3003.0,
        6000.0,
    )
    .await
    .unwrap();
    let blocked: Option<String> =
        sqlx::query_scalar("SELECT member_id FROM github_members WHERE github_id = 9015")
            .fetch_optional(db)
            .await
            .unwrap();
    assert!(blocked.is_none());
    assert!(repo
        .provision_device_member(9015, "blocked-gh", &[], false, 3004.0)
        .await
        .unwrap()
        .is_none());
    let existing_device = repo
        .provision_device_member(9014, "refreshed-handle", &[], false, 3005.0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(existing_device.0, "Demoted");
    let refreshed_login: String =
        sqlx::query_scalar("SELECT login FROM github_members WHERE github_id = 9014")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(refreshed_login, "refreshed-handle");

    // Revoking a secondary/draft_verifier PAT must not clear sibling PAT's prover_instances,
    // leased nodes, or active contribution sessions.
    let pat_a = InsertPatParams {
        token_id: "pat_multi_a".into(),
        token_hash: "tok_hash_multi_a".into(),
        token_hint: "pmt_a...aaaa".into(),
        label: "prover-primary".into(),
        member_id: "Demoted".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        created_by: "Demoted".into(),
        created_at: 3010.0,
        expires_at: None,
    };
    let pat_b = InsertPatParams {
        token_id: "pat_multi_b".into(),
        token_hash: "tok_hash_multi_b".into(),
        token_hint: "pmt_b...bbbb".into(),
        label: "prover-extra".into(),
        member_id: "Demoted".into(),
        role: "prover".into(),
        roles: vec!["prover".into()],
        created_by: "Demoted".into(),
        created_at: 3011.0,
        expires_at: None,
    };
    let pat_v = InsertPatParams {
        token_id: "pat_multi_v".into(),
        token_hash: "tok_hash_multi_v".into(),
        token_hint: "pmt_v...vvvv".into(),
        label: "verifier".into(),
        member_id: "Demoted".into(),
        role: "draft_verifier".into(),
        roles: vec!["draft_verifier".into()],
        created_by: "Demoted".into(),
        created_at: 3012.0,
        expires_at: None,
    };
    repo.create_member_token(&pat_a, 20).await.unwrap();
    repo.create_member_token(&pat_b, 20).await.unwrap();
    repo.create_member_token(&pat_v, 20).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO prover_instances(member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at)
         VALUES ('Demoted', 1, 'Demoted:1', 1, 'sess_a', 'tok_hash_multi_a', 3012.0);
         INSERT INTO nodes(node_id, task_id, statement, imports, status, claimed_by, lease_expires_at)
         VALUES ('multi-pat-node', 'revoke-task', 'True', '[]', 'LEASED', 'Demoted:1', 4000);
         INSERT INTO contribution_sessions(task_id, node_id, agent_id, member_key, started_at, last_activity_at)
         VALUES ('revoke-task', 'multi-pat-node', 'Demoted:1', 'Demoted', 3012.0, 3013.0);",
    )
    .execute(db)
    .await
    .unwrap();
    // Revoke unused duplicate prover PAT B and draft_verifier PAT V.
    repo.revoke_own_member_token("Demoted", "pat_multi_b", 3015.0)
        .await
        .unwrap();
    repo.revoke_own_member_token("Demoted", "pat_multi_v", 3016.0)
        .await
        .unwrap();
    let intact_inst: Option<String> = sqlx::query_scalar(
        "SELECT session_hash FROM prover_instances WHERE member_id = 'Demoted' AND slot = 1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(intact_inst.as_deref(), Some("sess_a"));
    let intact_node: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'multi-pat-node'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(intact_node, "LEASED");
    let intact_session: String = sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions WHERE node_id = 'multi-pat-node'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(intact_session, "ACTIVE");
    // Revoking primary PAT A clears its attached prover_instance and releases its lease/session.
    repo.revoke_own_member_token("Demoted", "pat_multi_a", 3020.0)
        .await
        .unwrap();
    let cleared_inst: Option<String> = sqlx::query_scalar(
        "SELECT session_hash FROM prover_instances WHERE member_id = 'Demoted' AND slot = 1",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert!(cleared_inst.is_none());
    let released_node: String =
        sqlx::query_scalar("SELECT status FROM nodes WHERE node_id = 'multi-pat-node'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(released_node, "OPEN");
}

/// #411 §3: `request_key` is the idempotency key for `publish_global_notice`. Concurrent retries
/// of the same request must replay the committed notice instead of racing into a unique
/// violation on `global_notices(publisher, request_key)`.
#[tokio::test]
async fn postgres_concurrent_publish_global_notice_replays_the_committed_notice() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping concurrent publish contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_notice").await;
    let config = PgPoolConfig {
        max_connections: 8,
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };

    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let pool = PgPoolHandle::connect(&config).await.unwrap();
            let repo = PgRepositories::new(pool.clone());

            let params = PublishNoticeDbParams {
                publisher: "admin".into(),
                request_key: "pg-rk-concurrent".into(),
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
            };

            // Hold the table lock first, so every retry passes its lookup and queues on the
            // INSERT before any of them commits. Releasing it makes the retries race for real.
            let mut blocker = pool.begin_read_write().await.unwrap();
            sqlx::query("LOCK TABLE global_notices IN EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();

            let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(4));
            let mut publishes = tokio::task::JoinSet::new();
            for _ in 0..4 {
                let repo = repo.clone();
                let params = params.clone();
                let barrier = barrier.clone();
                publishes.spawn(async move {
                    barrier.wait().await;
                    repo.publish_global_notice(&params).await
                });
            }

            tokio::time::sleep(Duration::from_millis(300)).await;
            blocker.commit().await.unwrap();

            let mut ids = Vec::new();
            while let Some(joined) = publishes.join_next().await {
                let notice = joined
                    .unwrap()
                    .expect("a concurrent retry must replay the committed notice");
                ids.push(notice.id);
            }
            assert!(
                ids.iter().all(|id| *id == ids[0]),
                "every retry must return the same notice: {ids:?}"
            );

            let rows: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM global_notices \
                 WHERE publisher='admin' AND request_key='pg-rk-concurrent'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(
                rows, 1,
                "a concurrent retry must not create a second notice"
            );
            pool.close().await;
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

/// #411 §3: a retry whose `now` already reached `expires_at` must still replay the notice a
/// concurrent publisher commits under the same `request_key`. Without serializing same-key
/// publishes, the retry's lookup cannot see the in-flight row and it fails the time-window
/// validation before ever reaching the replay.
#[tokio::test]
async fn postgres_publish_global_notice_replays_a_prepared_same_key_notice() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping prepared publish contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_prepared").await;
    let config = PgPoolConfig {
        max_connections: 8,
        statement_timeout: Some(Duration::from_secs(15)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };

    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let pool = PgPoolHandle::connect(&config).await.unwrap();
            let repo = PgRepositories::new(pool.clone());

            let publish = |now: f64| PublishNoticeDbParams {
                publisher: "admin".into(),
                request_key: "pg-rk-prepared".into(),
                body: "Maintenance soon".into(),
                audience: "human".into(),
                level: "info".into(),
                public: true,
                action: "inform".into(),
                task_id: None,
                starts_at: None,
                expires_at: Some(2400.0),
                deadline: None,
                now,
            };

            // Hold the table lock so the first publisher commits its insert only after the
            // retry has already started.
            let mut blocker = pool.begin_read_write().await.unwrap();
            sqlx::query("LOCK TABLE global_notices IN EXCLUSIVE MODE")
                .execute(&mut *blocker)
                .await
                .unwrap();

            let first_repo = repo.clone();
            let mut first = tokio::task::JoinSet::new();
            first.spawn(async move { first_repo.publish_global_notice(&publish(2300.0)).await });

            // Only this schema's blocked INSERT proves that the first publisher
            // owns the request key. Parallel tests also hold unrelated advisory locks.
            let publisher_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(pid) = sqlx::query_scalar(
                        "SELECT pid FROM pg_locks WHERE relation = 'global_notices'::regclass
                         AND mode = 'RowExclusiveLock' AND NOT granted",
                    )
                    .fetch_optional(pool.pool())
                    .await
                    .unwrap()
                    {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("first publisher blocked on the notice insert");

            // The retry's `now` is past `expires_at`, so its own window is already invalid.
            let retry_repo = repo.clone();
            let mut retry = tokio::task::JoinSet::new();
            retry.spawn(async move { retry_repo.publish_global_notice(&publish(2500.0)).await });
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let waiting: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                         WHERE locktype = 'advisory' AND NOT granted
                         AND $1 = ANY(pg_blocking_pids(pid)))",
                    )
                    .bind(publisher_pid)
                    .fetch_one(pool.pool())
                    .await
                    .unwrap();
                    if waiting {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("retry blocked by the first publisher");

            blocker.commit().await.unwrap();

            let committed = first
                .join_next()
                .await
                .unwrap()
                .unwrap()
                .expect("the first publish commits");
            let replayed = retry
                .join_next()
                .await
                .unwrap()
                .unwrap()
                .expect("a retry must replay the committed notice, not fail its time window");
            assert_eq!(replayed.id, committed.id);

            let rows: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM global_notices \
                 WHERE publisher='admin' AND request_key='pg-rk-prepared'",
            )
            .fetch_one(pool.pool())
            .await
            .unwrap();
            assert_eq!(rows, 1, "the retry must not create a second notice");
            pool.close().await;
        }))
        .await;

    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
