//! Phase 4 PostgreSQL 16 integration tests for `SchemaMigrationRepository` and
//! `AccountAdminRepository` against the canonical Rust-bootstrapped schema.

#[path = "common/bootstrap.rs"]
mod bootstrap;
#[path = "pg_account_admin_integration/lock_order.rs"]
mod lock_order;
use pm_data::{
    AccountAdminRepository, ClusterRepository, DataError, PgPoolConfig, PgPoolHandle,
    PgRepositories, SchemaMigrationRepository,
};
use pm_domain::*;
use std::{
    env,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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
            ProverIssuer::Other("issuer_1"),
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
            ProverIssuer::Other("issuer_2"),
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

    // 4. Invites -> redeem -> promote trust -> revoke member token
    let inv = repo
        .create_invite(&InsertInviteParams {
            invite_id: "inv_0001".into(),
            code_hash: "code_hash_0001".into(),
            code_hint: "pmi_00…0001".into(),
            role: "planner".into(),
            roles: vec!["planner".into()],
            max_uses: 1,
            expires_at: Some(5000.0),
            created_by: Some("admin".into()),
            created_at: 2100.0,
            note: "pg test".into(),
        })
        .await
        .unwrap();
    assert!(inv.active);

    let redeemed = repo
        .redeem_invite(&RedeemInviteDbParams {
            code_hash: "code_hash_0001".into(),
            member_id: "Euler_PG".into(),
            requested_roles: Some(vec!["planner".into(), "verifier".into()]),
            reserved_members: vec![],
            token_id: "tok_0001".into(),
            token_hash: "tok_hash_0001".into(),
            token_hint: "pm_000…0001".into(),
            now: 2110.0,
        })
        .await
        .unwrap();
    assert_eq!(redeemed.role, "planner");
    assert_eq!(redeemed.roles, vec!["draft_verifier", "planner"]);

    let promoted = repo
        .set_member_token_trusted("tok_0001", true, 2120.0)
        .await
        .unwrap();
    assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);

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

    let revoked_tok = repo.revoke_member_token("tok_0001", 2130.0).await.unwrap();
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
    repo.revoke_member_token("tok_0001", 2140.0).await.unwrap();
    assert_eq!(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM exploration_events WHERE kind = 'revoked' AND work_id IN (100, 101)",
    ).fetch_one(pool.pool()).await.unwrap(), 1);

    // 5. GitHub OAuth flow (single-use) & session lifecycle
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

    repo.create_github_session("gh_sess_1", 99, "euler-gh", 2220.0, 5000.0)
        .await
        .unwrap();
    assert!(repo.delete_github_session("gh_sess_1").await.unwrap());
    assert!(!repo.delete_github_session("gh_sess_1").await.unwrap());

    // 5b. GitHub device credential: INSERT + ON CONFLICT(github_id,name,role) DO UPDATE token_hash
    repo.create_github_device(4242, "laptop", "prover", "dev_tok_a")
        .await
        .unwrap();
    repo.create_github_device(4242, "laptop", "prover", "dev_tok_b")
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM github_devices WHERE github_id = 4242",)
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT token_hash FROM github_devices \
             WHERE github_id = 4242 AND name = 'laptop' AND role = 'prover'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap(),
        "dev_tok_b"
    );
    repo.create_github_device(4242, "laptop", "draft_verifier", "dev_tok_c")
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM github_devices WHERE github_id = 4242",)
            .fetch_one(pool.pool())
            .await
            .unwrap(),
        2
    );

    // 5c. Device-flow repo additions (#416 Cut 2): verifier mutual-exclusion
    // delete, replacement issuer fence (instances.release_issuer) and the
    // account pending read.
    repo.create_github_device(4242, "gpu", "draft_verifier", "dev_tok_draft")
        .await
        .unwrap();
    assert!(repo
        .delete_github_device(4242, "gpu", "draft_verifier")
        .await
        .unwrap());
    assert!(!repo
        .delete_github_device(4242, "gpu", "draft_verifier")
        .await
        .unwrap());

    repo.create_github_device(4242, "gpu2", "trusted_verifier", "dev_tok_trusted_old")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at) \
         VALUES('Fence', 1, 'Fence:prover-1-0001', 1, 'fence_sess', 'dev_tok_trusted_old', 10.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    repo.release_github_device_replacement(4242, "gpu2", "trusted_verifier", 3000.0)
        .await
        .unwrap();
    let (session, issuer): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT session_hash, issuer_hash FROM prover_instances WHERE agent_id = 'Fence:prover-1-0001'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(session, None);
    assert_eq!(issuer, None);
    // A triple with no device row is a no-op, not an error.
    repo.release_github_device_replacement(4242, "gpu2", "planner", 3001.0)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO github_requests(github_id, login, member_id, credential_hash, requested_at, request_id, roles) \
         VALUES(4343, 'pending-gh', 'Pending', 'cred', 1000.0, 'req_1', '[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert_eq!(
        repo.github_request_member(4343).await.unwrap(),
        Some("Pending".into())
    );
    assert_eq!(repo.github_request_member(9999).await.unwrap(), None);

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

    check_activation_atomicity(&pool, &repo).await;
    check_join_accounting(&pool, &repo).await;
    lock_order::check_membership_lock_order(&pool, &repo).await;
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
    let schema = format!(
        "pm_phase4_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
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

async fn check_activation_atomicity(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    let member = GitHubMemberRecord {
        github_id: 7171,
        member_id: "Activation".into(),
        roles: vec!["planner".into()],
        ..Default::default()
    };
    sqlx::query(
        r#"INSERT INTO github_members(github_id, login, member_id, roles, joined_at)
        VALUES (7171,'test','Activation','["planner"]',0)"#,
    )
    .execute(db)
    .await
    .unwrap();
    repo.create_github_session("activate_once", 7171, "test", 100., 5000.)
        .await
        .unwrap();
    repo.create_github_device(7171, "box", "prover", "old_digest")
        .await
        .unwrap();
    sqlx::query("INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
        VALUES('Activation',1,'Activation:prover-1-0001',1,'active_session','old_digest',1.)").execute(db).await.unwrap();
    let mut devices = [
        DeviceEnrollment {
            name: "box".into(),
            role: "prover".into(),
            token_hash: "replacement".into(),
        },
        DeviceEnrollment {
            name: "box".into(),
            role: "planner".into(),
            token_hash: "replacement".into(),
        },
    ];
    // Force a constraint failure on device two, after the issuer was fenced.
    assert!(repo
        .activate_github_devices("activate_once", &member, &devices, 200.)
        .await
        .is_err());
    let before: (String, String, i64) = sqlx::query_as(
        "SELECT token_hash,session_hash,
        (SELECT count(*) FROM github_audit WHERE github_id=7171)
        FROM github_devices JOIN prover_instances ON issuer_hash=token_hash WHERE github_id=7171",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(before, ("old_digest".into(), "active_session".into(), 0));
    devices[1].token_hash = "another_digest".into();
    let mut stale = member.clone();
    stale.roles = vec!["admin".into()];
    assert!(matches!(
        repo.activate_github_devices("activate_once", &stale, &devices, 201.)
            .await,
        Err(DataError::InvalidGitHubSession)
    ));
    let (l, r) = tokio::join!(
        repo.activate_github_devices("activate_once", &member, &devices, 204.),
        repo.activate_github_devices("activate_once", &member, &devices, 204.)
    );
    assert!(matches!(
        (l, r),
        (Ok(()), Err(DataError::InvalidGitHubSession))
            | (Err(DataError::InvalidGitHubSession), Ok(()))
    ));
    let after: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
       (SELECT count(*) FROM github_sessions WHERE github_id=7171),
       (SELECT count(*) FROM github_devices WHERE github_id=7171),
       (SELECT count(*) FROM github_audit WHERE github_id=7171 AND action='authorize_device'),
       (SELECT count(*) FROM prover_instances WHERE issuer_hash='old_digest')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(after, (0, 2, 2, 0));
    assert!(matches!(
        repo.prover_attach(
            "Activation",
            ProverIssuer::Device("old_digest"),
            1,
            "Activation:prover-1-0001",
            "stale_session",
            209.
        )
        .await,
        Err(DataError::InvalidGitHubSession)
    ));
    repo.prover_attach(
        "Activation",
        ProverIssuer::Device("replacement"),
        1,
        "Activation:prover-1-0001",
        "fresh_session",
        210.,
    )
    .await
    .unwrap();
}

async fn check_join_accounting(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    sqlx::query("INSERT INTO github_sessions(session_hash,github_id,login,expires_at) VALUES ('join-one',9001,'join-demo',5000),('join-two',9001,'join-demo',5000),('other',9002,'other',5000)").execute(db).await.unwrap();
    let mut join = GitHubJoinParams {
        bind_only: false,
        session_hash: "join-one".into(),
        code_hash: None,
        open_registration: true,
        member_id: "JoinDemo".into(),
        roles: vec!["prover".into()],
        now: 3000.,
    };
    for (session, at) in [("join-one", 5000.), ("absent", 3000.)] {
        join.session_hash = session.into();
        join.now = at;
        let Err(error) = repo.join_github(&join, &[]).await else {
            panic!("invalid session accepted")
        };
        assert!(matches!(error.into_domain(), DomainError::Unauthorized(_)));
    }
    join.session_hash = "join-one".into();
    join.now = 3000.;
    join.open_registration = false;
    // Closed registration stays invite-only for first-time members (#515
    // review): even the automatic low-tier grant requires an invite here.
    assert!(matches!(
        repo.join_github(&join, &[]).await,
        Err(DataError::NotFound(_))
    ));
    join.open_registration = true;
    // A schema-level advisory lock with the same numeric ID must not block a join.
    let mut lock = db.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(9001::bigint)")
        .execute(&mut *lock)
        .await
        .unwrap();
    // #515: a first-time join also carries the automatic low-tier grants, so
    // the joined role set is the sorted union of defaults and the request.
    let mut joined_roles =
        tokio::time::timeout(Duration::from_secs(5), repo.join_github(&join, &[]))
            .await
            .unwrap()
            .unwrap()
            .roles;
    joined_roles.sort();
    assert_eq!(
        joined_roles,
        vec!["draft_verifier".to_string(), "prover".to_string()]
    );
    lock.rollback().await.unwrap();

    // A second session for the same account can use the other low-tier grant.
    // Repeated login must neither change the binding nor duplicate its audit.
    join.session_hash = "join-two".into();
    join.roles = vec!["draft_verifier".into()];
    let mut repeated = repo.join_github(&join, &[]).await.unwrap().roles;
    repeated.sort();
    assert_eq!(repeated, joined_roles);
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM github_audit WHERE github_id=9001 AND member_id='JoinDemo'",
    )
    .fetch_all(db)
    .await
    .unwrap();
    assert_eq!(actions, ["bind"]);

    join.session_hash = "join-one".into();
    join.roles = vec!["planner".into()];
    assert!(repo.join_github(&join, &[]).await.is_err());
    repo.create_invite(&InsertInviteParams {
        invite_id: "join-invite".into(),
        code_hash: "synthetic-join-code".into(),
        code_hint: "fixture".into(),
        role: "planner".into(),
        roles: vec!["planner".into()],
        max_uses: 2,
        expires_at: Some(5000.),
        created_by: Some("admin".into()),
        created_at: 2999.,
        note: "fixture".into(),
    })
    .await
    .unwrap();
    join.code_hash = Some("synthetic-join-code".into());
    let other = GitHubJoinParams {
        bind_only: false,
        session_hash: "join-two".into(),
        code_hash: join.code_hash.clone(),
        open_registration: true,
        member_id: join.member_id.clone(),
        roles: join.roles.clone(),
        now: 3001.,
    };
    let (a, b) = tokio::join!(repo.join_github(&join, &[]), repo.join_github(&other, &[]));
    // #515: the member already carries the automatic draft_verifier from the
    // first join, and the planner branch of extend_member_roles replaces only
    // prover, so the granted set keeps draft_verifier alongside planner.
    assert_eq!(a.unwrap().roles, ["draft_verifier", "planner"]);
    assert_eq!(b.unwrap().roles, ["draft_verifier", "planner"]);
    join.session_hash = "other".into();
    join.member_id = "joindemo".into();
    assert!(matches!(
        repo.join_github(&join, &[]).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT uses_count FROM invite_codes WHERE invite_id='join-invite'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM github_audit WHERE github_id=9001 AND action='grant_planner'"
        )
        .fetch_one(db)
        .await
        .unwrap(),
        1
    );

    // #968: reserved names, pending legacy bindings, and removed memberships must
    // never bind or reactivate on open-registration joins.
    sqlx::query(
        "INSERT INTO github_sessions(session_hash,github_id,login,expires_at) VALUES \
         ('join-reserved',9003,'reserved-gh',5000),\
         ('join-pending',9004,'pending-gh',5000),\
         ('join-removed',9005,'removed-gh',5000)",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_requests(github_id,login,member_id,credential_hash,requested_at,request_id,roles) \
         VALUES (9004,'pending-gh','PendingLegacy','legacy-h',2999,'req-9004','[\"prover\"]')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at,legacy_blocked) \
         VALUES (9005,'removed-gh','removed-gh','[]',2999,1)",
    )
    .execute(db)
    .await
    .unwrap();
    let default_roles: Vec<String> = DEFAULT_NEW_MEMBER_GRANTS
        .iter()
        .map(|&r| r.to_string())
        .collect();
    assert!(matches!(
        repo.join_github(
            &GitHubJoinParams {
                bind_only: false,
                session_hash: "join-reserved".into(),
                code_hash: None,
                open_registration: true,
                member_id: "reserved-gh".into(),
                roles: default_roles.clone(),
                now: 3002.,
            },
            &["Reserved-GH".into()],
        )
        .await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.join_github(
            &GitHubJoinParams {
                bind_only: false,
                session_hash: "join-pending".into(),
                code_hash: None,
                open_registration: true,
                member_id: "pending-gh".into(),
                roles: default_roles.clone(),
                now: 3002.,
            },
            &[],
        )
        .await,
        Err(DataError::Conflict(_))
    ));
    assert!(matches!(
        repo.join_github(
            &GitHubJoinParams {
                bind_only: false,
                session_hash: "join-removed".into(),
                code_hash: None,
                open_registration: true,
                member_id: "removed-gh".into(),
                roles: default_roles,
                now: 3002.,
            },
            &[],
        )
        .await,
        Err(DataError::NotFound(_))
    ));
    let removed_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id=9005")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(removed_roles, "[]");

    // #968 TOCTOU guard: empty requested roles seed DEFAULT_NEW_MEMBER_GRANTS for a
    // brand-new account, while remaining a strict no-op for an existing ["prover"] member.
    sqlx::query(
        "INSERT INTO github_sessions(session_hash,github_id,login,expires_at) VALUES \
         ('join-empty-new',9006,'empty-req-gh',5000),\
         ('join-empty-demoted',9007,'demoted-gh',5000)",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at) \
         VALUES (9007,'demoted-gh','demoted-gh','[\"prover\"]',2999)",
    )
    .execute(db)
    .await
    .unwrap();
    let mut auto_new = repo
        .join_github(
            &GitHubJoinParams {
                bind_only: false,
                session_hash: "join-empty-new".into(),
                code_hash: None,
                open_registration: true,
                member_id: "empty-req-gh".into(),
                roles: Vec::new(),
                now: 3003.,
            },
            &[],
        )
        .await
        .unwrap()
        .roles;
    auto_new.sort();
    assert_eq!(
        auto_new,
        vec!["draft_verifier".to_string(), "prover".to_string()]
    );
    let existing_prover = repo
        .join_github(
            &GitHubJoinParams {
                bind_only: false,
                session_hash: "join-empty-demoted".into(),
                code_hash: None,
                open_registration: true,
                member_id: "demoted-gh".into(),
                roles: Vec::new(),
                now: 3003.,
            },
            &[],
        )
        .await
        .unwrap();
    assert_eq!(existing_prover.roles, vec!["prover".to_string()]);
    let demoted_roles: String =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id=9007")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(demoted_roles, r#"["prover"]"#);
    let demoted_audits: i64 =
        sqlx::query_scalar("SELECT count(*) FROM github_audit WHERE github_id=9007")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(demoted_audits, 0);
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
    let schema = format!(
        "pm_notice_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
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
    let schema = format!(
        "pm_prepared_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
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
