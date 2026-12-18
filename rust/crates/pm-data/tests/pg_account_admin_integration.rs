//! Phase 4 PostgreSQL 16 integration tests for `SchemaMigrationRepository` and
//! `AccountAdminRepository` against the canonical Rust-bootstrapped schema.

#[path = "common/bootstrap.rs"]
mod bootstrap;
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
    check_membership_lock_order(&pool, &repo).await;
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
}

async fn wait_until_blocked_by(db: &sqlx::PgPool, holder_pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM pg_stat_activity
                 WHERE $1 = ANY(pg_blocking_pids(pid))
             )",
        )
        .bind(holder_pid)
        .fetch_one(db)
        .await
        .unwrap();
        if blocked {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for transaction to block on pid {holder_pid}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_nowait_lockable(db: &sqlx::PgPool, queries: &[&str]) {
    let mut probe = db.begin().await.unwrap();
    for sql in queries {
        sqlx::query(sql)
            .execute(&mut *probe)
            .await
            .unwrap_or_else(|e| panic!("expected NOWAIT lock to succeed for `{sql}`: {e}"));
    }
    probe.rollback().await.unwrap();
}

async fn check_membership_lock_order(pool: &PgPoolHandle, repo: &PgRepositories) {
    let db = pool.pool();
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES('lock-task','LockMod','True','[]','lean')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
         VALUES(7777,'lockuser','LockTest','[\"prover\"]',1.0)",
    )
    .execute(db)
    .await
    .unwrap();
    for (nid, agent) in [
        ("lock-n-a", "LockTest:prover-2"),
        ("lock-n-b", "LockTest:prover-1"),
        ("lock-n-c", "LockTest"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_expires_at)
             VALUES($1,'lock-task','True','[]','LEASED',$2,9999.0)",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
             VALUES('lock-task',$1,$2,'LockTest',10.0,20.0,'ACTIVE')",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
    }
    repo.create_github_device(7777, "box1", "prover", "lock-dev-1")
        .await
        .unwrap();
    repo.create_github_device(7777, "box2", "prover", "lock-dev-2")
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
         VALUES('LockTest',1,'LockTest:prover-1',1,'lock-s1','lock-dev-1',10.0),
               ('LockTest',2,'LockTest:prover-2',1,'lock-s2','lock-dev-2',10.0)",
    )
    .execute(db)
    .await
    .unwrap();

    // Path A: manage_github(remove) must lock github_devices BEFORE prover_instances,
    // nodes, and contribution_sessions (matching prover_attach).
    let mut holder = db.begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM github_devices WHERE token_hash = 'lock-dev-1' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let repo_a = repo.clone();
    let task_a = tokio::task::spawn_local(async move {
        repo_a
            .manage_github(
                "admin",
                GitHubManagement::Membership {
                    uid: 7777,
                    roles: None,
                },
                &LegacyMembers::default(),
                4000.0,
            )
            .await
    });
    wait_until_blocked_by(db, holder_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM prover_instances WHERE member_id = 'LockTest' FOR UPDATE NOWAIT",
            "SELECT 1 FROM nodes WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder.commit().await.unwrap();
    task_a.await.unwrap().unwrap();

    let after_remove: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM github_devices WHERE github_id = 7777),
            (SELECT count(*) FROM prover_instances WHERE member_id = 'LockTest' AND session_hash IS NOT NULL),
            (SELECT count(*) FROM nodes WHERE task_id = 'lock-task' AND status = 'LEASED'),
            (SELECT count(*) FROM contribution_sessions WHERE task_id = 'lock-task' AND outcome = 'ACTIVE')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(after_remove, (0, 0, 0, 0));

    // Path B (role change): nodes (ascending node_id) must be locked BEFORE contribution_sessions.
    sqlx::query(
        "UPDATE github_members SET roles = '[\"prover\",\"planner\"]' WHERE github_id = 7777",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE prover_instances SET session_hash = 'lock-s1-b', last_seen_at = 4050.0
         WHERE agent_id = 'LockTest:prover-1'",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE prover_instances SET session_hash = 'lock-s2-b', last_seen_at = 4050.0
         WHERE agent_id = 'LockTest:prover-2'",
    )
    .execute(db)
    .await
    .unwrap();
    for (nid, agent) in [
        ("lock-n-a", "LockTest:prover-2"),
        ("lock-n-b", "LockTest:prover-1"),
    ] {
        sqlx::query(
            "UPDATE nodes SET status = 'LEASED', claimed_by = $2, lease_expires_at = 9999.0
             WHERE node_id = $1",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
             VALUES('lock-task',$1,$2,'LockTest',4050.0,4060.0,'ACTIVE')",
        )
        .bind(nid)
        .bind(agent)
        .execute(db)
        .await
        .unwrap();
    }
    let mut holder_b = db.begin().await.unwrap();
    let holder_b_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_b)
        .await
        .unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'lock-n-a' FOR UPDATE")
        .execute(&mut *holder_b)
        .await
        .unwrap();
    let repo_b = repo.clone();
    let task_b = tokio::task::spawn_local(async move {
        repo_b
            .manage_github(
                "admin",
                GitHubManagement::Membership {
                    uid: 7777,
                    roles: Some(vec!["prover".into()]),
                },
                &LegacyMembers::default(),
                4100.0,
            )
            .await
    });
    wait_until_blocked_by(db, holder_b_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM nodes WHERE node_id = 'lock-n-b' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder_b.commit().await.unwrap();
    task_b.await.unwrap().unwrap();

    // Path B (prover_revoke -> release_prover_agent_tx): nodes BEFORE contribution_sessions.
    sqlx::query(
        "UPDATE prover_instances SET enabled = 1, session_hash = 'lock-s1-c', last_seen_at = 4150.0
         WHERE agent_id = 'LockTest:prover-1'",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE nodes SET status = 'LEASED', claimed_by = 'LockTest:prover-1', lease_expires_at = 9999.0
         WHERE node_id IN ('lock-n-a', 'lock-n-b')",
    )
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO contribution_sessions(task_id,node_id,agent_id,member_key,started_at,last_activity_at,outcome)
         VALUES('lock-task','lock-n-a','LockTest:prover-1','LockTest',4150.0,4160.0,'ACTIVE'),
               ('lock-task','lock-n-b','LockTest:prover-1','LockTest',4150.0,4160.0,'ACTIVE')",
    )
    .execute(db)
    .await
    .unwrap();
    let mut holder_c = db.begin().await.unwrap();
    let holder_c_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder_c)
        .await
        .unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'lock-n-a' FOR UPDATE")
        .execute(&mut *holder_c)
        .await
        .unwrap();
    let repo_c = repo.clone();
    let task_c = tokio::task::spawn_local(async move {
        repo_c
            .prover_revoke("LockTest", "LockTest:prover-1", "lock-s1-c", 4200.0)
            .await
    });
    wait_until_blocked_by(db, holder_c_pid).await;
    assert_nowait_lockable(
        db,
        &[
            "SELECT 1 FROM nodes WHERE node_id = 'lock-n-b' FOR UPDATE NOWAIT",
            "SELECT 1 FROM contribution_sessions WHERE task_id = 'lock-task' FOR UPDATE NOWAIT",
        ],
    )
    .await;
    holder_c.commit().await.unwrap();
    task_c.await.unwrap().unwrap();

    let after_revoke: (i64, i64) = sqlx::query_as(
        "SELECT
            (SELECT count(*) FROM nodes WHERE task_id = 'lock-task' AND status = 'LEASED'),
            (SELECT count(*) FROM contribution_sessions WHERE task_id = 'lock-task' AND outcome = 'ACTIVE')",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(after_revoke, (0, 0));
}
