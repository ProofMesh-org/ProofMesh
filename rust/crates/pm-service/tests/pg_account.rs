//! Account, Prover instance, Personal Access Token (`pmt_`), GitHub Web session,
//! admin control, and schema migration service tests against real PostgreSQL 16 (`PgRepositories`).

use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::*;
use pm_service::account::{
    migration_checksum, sha256_hex, AdminControlService, GitHubAccountService, PatTokenService,
    ProverInstanceService, SchemaMigrationService, SecretGenerator,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct Cleanup {
    admin: PgPoolHandle,
    pool: PgPoolHandle,
    schema: String,
}

impl Cleanup {
    async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn fixture() -> Option<(PgPoolHandle, PgRepositories, Cleanup)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let suffix: String = sqlx::query_scalar("SELECT replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(admin.pool())
        .await
        .unwrap();
    let schema = format!("pm_account_svc_{suffix}");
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
    let repo = PgRepositories::new(pool.clone());
    let cleanup = Cleanup {
        admin,
        pool: pool.clone(),
        schema,
    };
    Some((pool, repo, cleanup))
}

struct FixedSecrets(AtomicU64);

impl FixedSecrets {
    fn new() -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(1)))
    }
}

impl SecretGenerator for FixedSecrets {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        let n = self.0.fetch_add(1, Ordering::Relaxed) as u8;
        Ok((0..len).map(|i| n.wrapping_add(i as u8)).collect())
    }
}

async fn seed_member(
    pool: &PgPoolHandle,
    github_id: i64,
    login: &str,
    member_id: &str,
    roles: &[&str],
    joined_at: f64,
) {
    let encoded = serde_json::to_string(roles).unwrap();
    sqlx::query(
        "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(github_id)
    .bind(login)
    .bind(member_id)
    .bind(encoded)
    .bind(joined_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn fetch_member_roles(pool: &PgPoolHandle, github_id: i64) -> Option<Vec<String>> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT roles FROM github_members WHERE github_id = $1")
            .bind(github_id)
            .fetch_optional(pool.pool())
            .await
            .unwrap();
    raw.map(|r| serde_json::from_str(&r).unwrap())
}

async fn member_count(pool: &PgPoolHandle) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM github_members")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn schema_migration_checksum_matches_python_and_detects_drift() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let def1 = MigrationDefinition {
        version: 1,
        name: "verifier-hot-partial-indexes".into(),
        sql: "CREATE INDEX IF NOT EXISTS x ON y(z);".into(),
    };
    let def2 = MigrationDefinition {
        version: 2,
        name: "verifier-admission-tiers".into(),
        sql: "ALTER TABLE verifier_admissions DROP COLUMN IF EXISTS image;".into(),
    };
    let c1 = migration_checksum(&def1.name, &def1.sql);

    sqlx::query("DELETE FROM schema_migrations")
        .execute(pool.pool())
        .await
        .unwrap();
    for (version, name, applied_at, checksum) in [
        (0_i32, SCHEMA_MIGRATION_BASELINE_NAME, 10.0_f64, ""),
        (1, def1.name.as_str(), 11.0, c1.as_str()),
        // Pre-checksum build recorded empty checksum for version 2
        (2, def2.name.as_str(), 12.0, ""),
        // Future version (downgrade-compatible)
        (9, "future-migration", 20.0, "deadbeef"),
    ] {
        sqlx::query(
            "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(version)
        .bind(name)
        .bind(applied_at)
        .bind(checksum)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let svc = SchemaMigrationService::new(repo);
    let report = svc
        .verify_startup_migrations(&[def1.clone(), def2.clone()], true)
        .await
        .unwrap();
    assert!(report.baseline_recorded);
    assert_eq!(report.highest_version, 9);
    assert_eq!(report.adopted_checksums, vec![2]);
    assert_eq!(report.ahead_versions, vec![9]);
    assert!(report.missing_versions.is_empty());

    // Now tamper with def2 SQL -> must fail fast with Conflict
    let mut tampered = def2;
    tampered.sql = "ALTER TABLE verifier_admissions ADD COLUMN oops INT;".into();
    let err = svc
        .verify_startup_migrations(&[def1, tampered], true)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Conflict(_)));
    assert!(err.to_string().contains("version 2"));
    cleanup.finish().await;
}

#[tokio::test]
async fn prover_instances_lifecycle_matches_instances_py() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = ProverInstanceService::new(repo, 4).with_secrets(FixedSecrets::new());

    // Snapshot auto-creates slot 1
    let snap = svc.snapshot("Ada", true, 100.0).await.unwrap();
    assert_eq!(snap.desired_count, 1);
    assert_eq!(snap.agents.len(), 1);
    assert_eq!(snap.agents[0].status, "offline");

    // Scale to 2 slots
    let snap2 = svc
        .configure("Ada", ProverConfigureCommand::Count(2), 101.0)
        .await
        .unwrap();
    assert_eq!(snap2.desired_count, 2);
    assert_eq!(snap2.agents.len(), 2);

    // Attach slot 1
    let attached = svc.attach("Ada", "issuer_hash_1", 1, 102.0).await.unwrap();
    assert!(attached.token.starts_with(PROVER_SESSION_PREFIX));

    // Double attach while online -> Conflict
    let conflict = svc
        .attach("Ada", "issuer_hash_2", 1, 110.0)
        .await
        .unwrap_err();
    assert!(matches!(conflict, DomainError::Conflict(_)));

    // Activity snapshot shows online + access_id
    let act = svc.snapshot("Ada", true, 115.0).await.unwrap();
    assert_eq!(act.online_count, Some(1));
    let access_id = act.agents[0].access_id.clone().unwrap();

    // Pulse succeeds while within TTL, then disconnect stops & clears session
    let session_hash = sha256_hex(&attached.token);
    let beat = svc.pulse(&session_hash, false, 120.0).await.unwrap();
    assert!(!beat.stop);
    assert!(beat.enabled);

    // Revoke with wrong access_id -> Conflict; right access_id -> OK
    assert!(matches!(
        svc.revoke("Ada", &attached.agent_id, "wrong_id", 121.0)
            .await
            .unwrap_err(),
        DomainError::Conflict(_)
    ));
    svc.revoke("Ada", &attached.agent_id, &access_id, 122.0)
        .await
        .unwrap();
    let after = svc.snapshot("Ada", false, 123.0).await.unwrap();
    assert!(!after.agents[0].enabled);
    assert_eq!(after.agents[0].status, "offline");
    cleanup.finish().await;
}

#[tokio::test]
async fn pat_create_list_trust_and_revoke_enforce_grants() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PatTokenService::new(repo).with_secrets(FixedSecrets::new());

    let caller_roles = BTreeSet::from(["planner".to_string(), "draft_verifier".to_string()]);
    let created = svc
        .create_pat(
            "Euler_1",
            &caller_roles,
            CreatePatInput {
                label: "cli".into(),
                roles: Some(vec!["maintainer".into(), "verifier".into()]),
                expires_hours: Some(24.0),
            },
            1000.0,
        )
        .await
        .unwrap();
    assert!(created.token.starts_with(PAT_PREFIX));
    assert_eq!(created.pat.role, "planner");
    assert_eq!(created.pat.roles, vec!["planner", "verifier"]);
    assert_eq!(created.pat.label, "cli");
    assert_eq!(created.pat.expires_at, Some(1000.0 + 24.0 * 3600.0));
    assert!(created.pat.active);

    // Caller cannot mint roles above own grants
    let escalated = svc
        .create_pat(
            "Euler_1",
            &caller_roles,
            CreatePatInput {
                label: "bad".into(),
                roles: Some(vec!["admin".into()]),
                expires_hours: None,
            },
            1005.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(escalated, DomainError::Forbidden(_)));

    // Own PAT list includes token metadata
    let own = svc.list_own_pats("Euler_1", 1010.0).await.unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].token_id, created.pat.token_id);

    // Promote to trusted_verifier (built-in verifier_workers retired in migration 0026)
    let promoted = svc
        .set_member_token_trusted(&created.pat.token_id, true, 1030.0)
        .await
        .unwrap();
    assert_eq!(promoted.roles, vec!["planner", "trusted_verifier"]);

    // Revoke token -> subsequent trust change rejected
    let revoked = svc
        .revoke_member_token(&created.pat.token_id, 1040.0)
        .await
        .unwrap();
    assert!(!revoked.active);
    assert!(matches!(
        svc.set_member_token_trusted(&created.pat.token_id, false, 1050.0)
            .await
            .unwrap_err(),
        DomainError::BadRequest(_)
    ));
    cleanup.finish().await;
}

#[tokio::test]
async fn github_oauth_flow_atomic_session_and_manage() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = GitHubAccountService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let pats = PatTokenService::new(repo).with_secrets(FixedSecrets::new());

    let started = svc.begin_oauth_flow("/", 500.0).await.unwrap();
    let browser = FixedSecrets::new();
    let callback_state = browser.token_urlsafe(32).unwrap();
    let expected_verifier = browser.token_urlsafe(48).unwrap();
    assert_eq!(started.state, callback_state);
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, "wrong", "code123", 510.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));
    let (verifier, next) = svc
        .consume_oauth_flow(&callback_state, &started.state, "code123", 510.0)
        .await
        .unwrap();
    assert_eq!(verifier, expected_verifier);
    assert_eq!(next, "/");
    assert!(matches!(
        svc.consume_oauth_flow(&callback_state, &started.state, "code123", 511.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // First session creation atomically provisions the default member row
    let bearer = svc
        .create_web_session(42, "ada-gh", &[], 520.0)
        .await
        .unwrap();
    assert!(bearer.starts_with(GITHUB_WEB_TOKEN_PREFIX));
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["draft_verifier".to_string(), "prover".to_string()])
    );

    let read = svc.account_read(&bearer, json!({}), 525.0).await.unwrap();
    assert_eq!(read.member_id.as_deref(), Some("ada-gh"));
    assert_eq!(read.tier, Some(CanonicalRole::Member));
    assert!(read.pending.is_none());
    assert!(read.devices.is_empty());

    // Mint a PAT for ada-gh, then remove via admin manage_github -> revokes session & PAT
    let pat = pats
        .create_pat(
            "ada-gh",
            &BTreeSet::from(["prover".to_string()]),
            CreatePatInput {
                label: "laptop".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            526.0,
        )
        .await
        .unwrap();
    let promoted = svc
        .manage_github(
            json!({"action": "roles", "github_id": 42, "roles": ["maintainer"]}),
            528.0,
        )
        .await
        .unwrap();
    assert!(promoted["deadline"].is_null());
    assert_eq!(promoted["requests"], json!([]));
    assert_eq!(promoted["audit"], json!([]));
    assert_eq!(promoted["legacy"], json!([]));
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["planner".to_string()])
    );

    svc.manage_github(json!({"action": "remove", "github_id": 42}), 530.0)
        .await
        .unwrap();
    assert_eq!(fetch_member_roles(&pool, 42).await, Some(Vec::new()));
    assert!(!svc.logout(&bearer).await.unwrap());
    let own = pats.list_own_pats("ada-gh", 531.0).await.unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].token_id, pat.pat.token_id);
    assert!(!own[0].active);
    cleanup.finish().await;
}

#[tokio::test]
async fn first_login_auto_provisions_idempotently_and_preserves_custom_and_removed_members() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let github = GitHubAccountService::new(repo).with_secrets(FixedSecrets::new());

    // First login auto-provisions default low-tier grants
    let s1 = github
        .create_web_session(42, "ada-gh", &[], 500.0)
        .await
        .unwrap();
    let s2 = github
        .create_web_session(42, "ada-gh", &[], 510.0)
        .await
        .unwrap();
    assert_ne!(s1, s2);
    assert_eq!(member_count(&pool).await, 1);
    assert_eq!(
        fetch_member_roles(&pool, 42).await,
        Some(vec!["draft_verifier".to_string(), "prover".to_string()])
    );

    // Removed member (`roles = []`) stays rejected and is never re-enabled
    seed_member(&pool, 47, "removed-gh", "removed", &[], 400.0).await;
    let removed_sess = github
        .create_web_session(47, "removed-gh", &[], 520.0)
        .await
        .unwrap();
    assert_eq!(fetch_member_roles(&pool, 47).await, Some(Vec::new()));
    assert!(matches!(
        github
            .account_read(&removed_sess, json!({}), 521.0)
            .await
            .unwrap_err(),
        DomainError::Forbidden(_)
    ));

    // Demoted member (`["prover"]`) does not regain `draft_verifier`
    seed_member(&pool, 48, "demoted-gh", "demoted", &["prover"], 400.0).await;
    github
        .create_web_session(48, "demoted-gh", &[], 530.0)
        .await
        .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 48).await,
        Some(vec!["prover".to_string()])
    );

    // Existing custom maintainer/planner member survives re-login untouched
    seed_member(&pool, 49, "linus-gh", "linus", &["planner"], 400.0).await;
    github
        .create_web_session(49, "linus-gh", &[], 540.0)
        .await
        .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 49).await,
        Some(vec!["planner".to_string()])
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn pat_enforces_active_cap_and_own_revocation_scope() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = PatTokenService::new(repo).with_secrets(FixedSecrets::new());
    let roles = BTreeSet::from(["prover".to_string()]);

    let mut first_id = String::new();
    for i in 0..PAT_MAX_ACTIVE_PER_MEMBER {
        let created = svc
            .create_pat(
                "Ada",
                &roles,
                CreatePatInput {
                    label: format!("tok-{i}"),
                    roles: Some(vec!["member".into()]),
                    expires_hours: None,
                },
                1000.0 + i as f64,
            )
            .await
            .unwrap();
        if i == 0 {
            first_id = created.pat.token_id;
        }
    }
    let over_cap = svc
        .create_pat(
            "Ada",
            &roles,
            CreatePatInput {
                label: "too-many".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            2000.0,
        )
        .await
        .unwrap_err();
    assert!(matches!(over_cap, DomainError::Conflict(_)));

    // Another member cannot revoke Ada's PAT
    assert!(matches!(
        svc.revoke_own_pat("Bob", &first_id, 2001.0)
            .await
            .unwrap_err(),
        DomainError::NotFound(_)
    ));

    // Revoking one frees a slot under the active cap
    let revoked = svc.revoke_own_pat("Ada", &first_id, 2002.0).await.unwrap();
    assert!(!revoked.active);
    let replacement = svc
        .create_pat(
            "Ada",
            &roles,
            CreatePatInput {
                label: "replacement".into(),
                roles: Some(vec!["member".into()]),
                expires_hours: None,
            },
            2003.0,
        )
        .await
        .unwrap();
    assert!(replacement.pat.active);
    cleanup.finish().await;
}

#[tokio::test]
async fn admin_notices_maintenance_and_runtime_settings_cas() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = AdminControlService::new(repo);

    let m = svc.set_maintenance(true, 100.0).await.unwrap();
    assert!(m.enabled);

    // Idempotent publish + conflict on mismatched reuse
    let input = PublishNoticeInput {
        publisher: "admin".into(),
        request_key: "rk-1".into(),
        body: "Scheduled pause".into(),
        audience: "agent".into(),
        level: "warning".into(),
        public: false,
        action: "pause".into(),
        task_id: None,
        starts_at: Some(200.0),
        expires_at: Some(900.0),
        deadline: None,
    };
    let mut secret_notice = input.clone();
    secret_notice.audience = "human".into();
    secret_notice.public = true;
    secret_notice.action = "inform".into();
    secret_notice.body = format!("example pm_agent_{}", "x".repeat(43));
    assert!(matches!(
        svc.publish_notice(secret_notice, 200.0).await,
        Err(DomainError::BadRequest(_))
    ));

    let n1 = svc.publish_notice(input.clone(), 200.0).await.unwrap();
    assert_eq!(n1.deadline, Some(500.0));
    let n2 = svc.publish_notice(input.clone(), 205.0).await.unwrap();
    assert_eq!(n1.id, n2.id);

    // Cannot revoke non-inform notice
    assert!(matches!(
        svc.revoke_notice(n1.id, "admin", 210.0).await.unwrap_err(),
        DomainError::BadRequest(_)
    ));
    cleanup.finish().await;
}

#[tokio::test]
async fn account_read_unauthorized_and_manage_github_cas_last_admin_guard() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = GitHubAccountService::new(repo).with_secrets(FixedSecrets::new());

    // C-005: empty and expired/missing bearers return Unauthorized (401).
    assert!(matches!(
        svc.account_read("", json!({}), 600.0).await.unwrap_err(),
        DomainError::Unauthorized(_)
    ));
    assert!(matches!(
        svc.account_read("pm_web_expired", json!({}), 600.0)
            .await
            .unwrap_err(),
        DomainError::Unauthorized(_)
    ));

    // C-007: seed sole active admin, verify CAS mismatch & last-admin lockout -> 409,
    // and verify roles are emitted as a JSON array.
    seed_member(&pool, 801, "admin-one", "admin-one", &["admin"], 500.0).await;
    let listed = svc.manage_github(json!({}), 601.0).await.unwrap();
    let row = listed["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["github_id"] == 801)
        .unwrap();
    assert_eq!(row["roles"], json!(["admin"]));

    assert!(matches!(
        svc.manage_github(
            json!({
                "action": "roles",
                "github_id": 801,
                "roles": ["member"],
                "expected_roles": ["member"],
            }),
            602.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));
    assert!(matches!(
        svc.manage_github(
            json!({
                "action": "remove",
                "github_id": 801,
                "expected_roles": ["admin"],
            }),
            603.0,
        )
        .await
        .unwrap_err(),
        DomainError::Conflict(_)
    ));

    // Adding a second admin unlocks demoting the first.
    seed_member(&pool, 802, "admin-two", "admin-two", &["admin"], 501.0).await;
    svc.manage_github(
        json!({
            "action": "roles",
            "github_id": 801,
            "roles": ["maintainer"],
            "expected_roles": ["admin"],
        }),
        604.0,
    )
    .await
    .unwrap();
    assert_eq!(
        fetch_member_roles(&pool, 801).await,
        Some(vec!["planner".to_string()])
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn pat_dynamic_role_intersection_and_revocation_expire_demotion_invalidate_auth() {
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let auth = AuthService::new(repo.clone(), StaticTokenConfig::default());
    let now = 10_000.0;

    seed_member(
        &pool,
        7001,
        "Ada",
        "Ada",
        &["planner", "draft_verifier"],
        1000.0,
    )
    .await;

    let insert_pat = |token_id: &str,
                      token: &str,
                      roles: serde_json::Value,
                      role: &str,
                      expires_at: Option<f64>| {
        let pool = pool.clone();
        let token_id = token_id.to_string();
        let token_hash = sha256_hex(token);
        let role = role.to_string();
        async move {
            sqlx::query(
                "INSERT INTO member_tokens(token_id, token_hash, token_hint, member_id, role, roles, created_at, expires_at)
                 VALUES ($1, $2, 'hint', 'Ada', $3, $4, 1000.0, $5)",
            )
            .bind(token_id)
            .bind(token_hash)
            .bind(role)
            .bind(roles.to_string())
            .bind(expires_at)
            .execute(pool.pool())
            .await
            .unwrap();
        }
    };

    // PAT1: PAT roles ["planner","draft_verifier"] while member roles are ["planner","draft_verifier"]
    // -> first check role intersection trims when member lacks draft_verifier.
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    let tok1 = "pmt_dynamic_roles_intersection_1";
    insert_pat(
        "tok-1",
        tok1,
        json!(["planner", "draft_verifier", "trusted_verifier"]),
        "planner",
        Some(now + 3600.0),
    )
    .await;

    let ctx = auth
        .resolve_identity(Credentials::Bearer(tok1), now)
        .await
        .unwrap();
    assert_eq!(ctx.member_id.as_deref(), Some("Ada"));
    assert_eq!(ctx.primary_role.as_deref(), Some("planner"));
    assert_eq!(
        ctx.roles,
        BTreeSet::from(["planner".to_string()]),
        "PAT roles trimmed to member's current roles"
    );
    assert!(!ctx.trusted_verifier);
    assert!(ctx.via_pat);
    assert!(auth
        .authenticate_mcp(Credentials::Bearer(tok1), now)
        .await
        .is_ok());

    // Member promoted to include draft_verifier: PAT still only grants its own intersection (draft_verifier joins).
    sqlx::query("UPDATE github_members SET roles = '[\"planner\",\"draft_verifier\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool()).await.unwrap();
    let ctx2 = auth
        .resolve_identity(Credentials::Bearer(tok1), now + 1.0)
        .await
        .unwrap();
    assert_eq!(
        ctx2.roles,
        BTreeSet::from(["planner".to_string(), "draft_verifier".to_string()])
    );

    // Member downgraded so planner no longer held: planner PAT's remaining role (if any) must exclude planner.
    // Give PAT roles ["planner", "trusted_verifier"] on a member with planner+trusted_verifier, then demote member to trusted_verifier only.
    let tok2 = "pmt_planner_trusted_combo_2";
    insert_pat(
        "tok-2",
        tok2,
        json!(["planner", "trusted_verifier"]),
        "planner",
        None,
    )
    .await;
    sqlx::query("UPDATE github_members SET roles = '[\"planner\",\"trusted_verifier\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool()).await.unwrap();
    let ctx3 = auth
        .resolve_identity(Credentials::Bearer(tok2), now)
        .await
        .unwrap();
    assert_eq!(ctx3.primary_role.as_deref(), Some("planner"));
    assert!(ctx3.roles.contains("trusted_verifier"));

    sqlx::query(
        "UPDATE github_members SET roles = '[\"trusted_verifier\"]' WHERE member_id = 'Ada'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let ctx4 = auth
        .resolve_identity(Credentials::Bearer(tok2), now + 1.0)
        .await
        .unwrap();
    assert!(
        !ctx4.roles.contains("planner"),
        "demoted member's old planner PAT must lose planner immediately"
    );
    assert_eq!(ctx4.primary_role.as_deref(), Some("trusted_verifier"));
    assert!(ctx4.verifier_only());
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok2), now + 2.0)
            .await,
        Err(DomainError::Forbidden(_))
    ));

    // Member roles = [] (removed member) -> Unauthorized on both resolve_identity and authenticate_mcp.
    sqlx::query("UPDATE github_members SET roles = '[]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok2), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok2), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    // Restore member roles and test expires_at == now -> Unauthorized (expires_at > now strict check).
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Ada'")
        .execute(pool.pool())
        .await
        .unwrap();
    let tok3 = "pmt_expiry_boundary_token_3";
    insert_pat("tok-3", tok3, json!(["planner"]), "planner", Some(now)).await;
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok3), now).await,
        Err(DomainError::Unauthorized(_))
    ));
    // One second before expiry it still authenticates (control proving token_hash & roles are valid).
    assert!(auth
        .resolve_identity(Credentials::Bearer(tok3), now - 1.0)
        .await
        .is_ok());

    // Setting revoked_at immediately invalidates an otherwise valid non-expired PAT (use tok1).
    assert!(auth
        .resolve_identity(Credentials::Bearer(tok1), now)
        .await
        .is_ok());
    sqlx::query("UPDATE member_tokens SET revoked_at = $1 WHERE token_id = 'tok-1'")
        .bind(now - 1.0)
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(tok1), now).await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        auth.authenticate_mcp(Credentials::Bearer(tok1), now).await,
        Err(DomainError::Unauthorized(_))
    ));

    cleanup.finish().await;
}

#[tokio::test]
async fn pat_auth_touches_last_used_at_and_default_slot_agent_id_is_deterministic() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let now = 1_700_001_000.0;
    seed_member(&pool, 909, "ada", "Ada", &["prover"], now - 100.0).await;

    let pat_svc = PatTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let caller_roles = BTreeSet::from(["prover".to_string()]);
    let issued = pat_svc
        .create_pat(
            "Ada",
            &caller_roles,
            CreatePatInput {
                label: "cli-test".into(),
                roles: Some(vec!["prover".into()]),
                expires_hours: None,
            },
            now,
        )
        .await
        .unwrap();
    assert!(issued.pat.last_used_at.is_none());

    let auth_svc = pm_service::auth::AuthService::new(
        repo.clone(),
        pm_service::auth::StaticTokenConfig::default(),
    );
    let _ctx = auth_svc
        .resolve_identity(
            pm_service::auth::Credentials::Bearer(&issued.token),
            now + 10.0,
        )
        .await
        .unwrap();
    let listed = pat_svc.list_own_pats("Ada", now + 10.0).await.unwrap();
    assert_eq!(listed[0].last_used_at, Some(now + 10.0));

    // Repeated read-only snapshots for a member without persisted slot rows must
    // return a stable deterministic slot-1 agent_id (never random per GET).
    let prover_svc = ProverInstanceService::new(repo, 4);
    let snap_a = prover_svc.snapshot("Ada", false, now + 20.0).await.unwrap();
    let snap_b = prover_svc.snapshot("Ada", false, now + 21.0).await.unwrap();
    assert_eq!(snap_a.agents[0].agent_id, snap_b.agents[0].agent_id);
    assert!(snap_a.agents[0].agent_id.starts_with("Ada:prover-"));

    cleanup.finish().await;
}

#[tokio::test]
async fn pg_member_token_lookup_distinguishes_member_disabled_from_permanently_invalid() {
    use pm_data::{AuthRepository, MemberTokenLookup};
    use pm_service::auth::{AuthService, Credentials, StaticTokenConfig};

    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let now = 20_000.0;
    seed_member(&pool, 8101, "grace", "Grace", &["planner"], now - 100.0).await;

    let pat_svc = PatTokenService::new(repo.clone()).with_secrets(FixedSecrets::new());
    let caller_roles = BTreeSet::from(["planner".to_string()]);
    let issued = pat_svc
        .create_pat(
            "Grace",
            &caller_roles,
            CreatePatInput {
                label: "neg-cache-pg".into(),
                roles: Some(vec!["planner".into()]),
                expires_hours: Some(1.0),
            },
            now,
        )
        .await
        .unwrap();
    let hash = sha256_hex(&issued.token);

    // 1. Unknown hash -> PermanentlyInvalid.
    assert!(matches!(
        repo.member_token_lookup(&sha256_hex("pmt_unknown_hash"), now)
            .await
            .unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));

    // 2. Active token -> Active.
    assert!(matches!(
        repo.member_token_lookup(&hash, now).await.unwrap(),
        MemberTokenLookup::Active(_)
    ));

    // 3. Emptying member roles -> MemberDisabled (NOT negative-cached; restoring works at 0ms).
    let auth = AuthService::new(repo.clone(), StaticTokenConfig::default());
    sqlx::query("UPDATE github_members SET roles = '[]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 1.0).await.unwrap(),
        MemberTokenLookup::MemberDisabled
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 1.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    // Restore roles immediately -> AuthService must NOT be blocked by negative cache!
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    let restored = auth
        .resolve_identity(Credentials::Bearer(&issued.token), now + 1.5)
        .await
        .expect("restored member must authenticate immediately at 0ms");
    assert_eq!(restored.member_id.as_deref(), Some("Grace"));

    // 4. Disjoint member roles (prover vs planner-only PAT) -> MemberDisabled, also immediately recoverable.
    sqlx::query("UPDATE github_members SET roles = '[\"prover\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 2.0).await.unwrap(),
        MemberTokenLookup::MemberDisabled
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 2.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    sqlx::query("UPDATE github_members SET roles = '[\"planner\"]' WHERE member_id = 'Grace'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(auth
        .resolve_identity(Credentials::Bearer(&issued.token), now + 2.5)
        .await
        .is_ok());

    // 5. Expired and revoked tokens -> PermanentlyInvalid.
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 3600.0).await.unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));
    pat_svc
        .revoke_own_pat("Grace", &issued.pat.token_id, now + 3.0)
        .await
        .unwrap();
    assert!(matches!(
        repo.member_token_lookup(&hash, now + 3.0).await.unwrap(),
        MemberTokenLookup::PermanentlyInvalid
    ));
    assert!(matches!(
        auth.resolve_identity(Credentials::Bearer(&issued.token), now + 3.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));

    cleanup.finish().await;
}
