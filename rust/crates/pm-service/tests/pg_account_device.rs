//! GitHub device-flow (`GitHubDeviceFlowService`) tests against real PostgreSQL 16
//! (`PgRepositories`), keeping the outbound `MockGitHubApi` HTTP test double.

use async_trait::async_trait;
use pm_data::{AccountAdminRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    DeviceActivateSpec, DevicePollOutcome, DomainError, GITHUB_DEVICE_TOKEN_VERSION,
    GITHUB_SETUP_TOKEN_PREFIX,
};
use pm_service::account::device::{
    enrollment_token, GitHubApiError, GitHubDeviceApi, GitHubDeviceCode, GitHubDeviceFlowService,
    GitHubProfile, GitHubTokenExchange,
};
use pm_service::account::{base64url_no_pad, sha256_hex, SecretGenerator};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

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
    let schema = format!("pm_account_dev_{suffix}");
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

// -------------------------------------------------------------------------
// Mock GitHub device API + deterministic secrets
// -------------------------------------------------------------------------

struct MockGitHubApi {
    code: Result<GitHubDeviceCode, GitHubApiError>,
    exchanges: Mutex<VecDeque<GitHubTokenExchange>>,
    profile: Result<GitHubProfile, GitHubApiError>,
    exchanged: Mutex<Vec<String>>,
}

impl Default for MockGitHubApi {
    fn default() -> Self {
        Self {
            code: Ok(GitHubDeviceCode {
                device_code: String::new(),
                user_code: String::new(),
                expires_in: 0,
                interval: 0,
            }),
            exchanges: Mutex::new(VecDeque::new()),
            profile: Ok(GitHubProfile {
                id: 0,
                login: String::new(),
            }),
            exchanged: Mutex::new(Vec::new()),
        }
    }
}

impl MockGitHubApi {
    fn approved() -> Self {
        Self {
            code: Ok(GitHubDeviceCode {
                device_code: "dev-code".into(),
                user_code: "ABCD-1234".into(),
                expires_in: 900,
                interval: 5,
            }),
            exchanges: Mutex::new(VecDeque::new()),
            profile: Ok(GitHubProfile {
                id: 42,
                login: "octo".into(),
            }),
            exchanged: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl GitHubDeviceApi for MockGitHubApi {
    async fn device_code(&self) -> Result<GitHubDeviceCode, GitHubApiError> {
        self.code.clone()
    }
    async fn exchange(&self, device_code: &str) -> Result<GitHubTokenExchange, GitHubApiError> {
        self.exchanged.lock().unwrap().push(device_code.to_string());
        Ok(self
            .exchanges
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(GitHubTokenExchange::Denied))
    }
    async fn profile(&self, _access_token: &str) -> Result<GitHubProfile, GitHubApiError> {
        self.profile.clone()
    }
}

/// Deterministic setup tokens so tests can derive expected enrollment values.
struct FixedSecretGenerator;

impl SecretGenerator for FixedSecretGenerator {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        Ok(vec![7u8; len])
    }
}

fn setup_bearer() -> String {
    format!(
        "{GITHUB_SETUP_TOKEN_PREFIX}{}",
        base64url_no_pad(&[7u8; 32])
    )
}

async fn seed_member(
    pool: &PgPoolHandle,
    github_id: i64,
    login: &str,
    member_id: &str,
    roles: &[&str],
) {
    let encoded = serde_json::to_string(roles).unwrap();
    sqlx::query(
        "INSERT INTO github_members (github_id, login, member_id, roles, joined_at) \
         VALUES ($1, $2, $3, $4, 0.0)",
    )
    .bind(github_id)
    .bind(login)
    .bind(member_id)
    .bind(encoded)
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn seed_ada(pool: &PgPoolHandle, roles: &[&str]) {
    seed_member(pool, 42, "octo", "Ada", roles).await;
}

async fn seed_session(
    pool: &PgPoolHandle,
    bearer: &str,
    github_id: i64,
    login: &str,
    expires_at: f64,
) {
    sqlx::query(
        "INSERT INTO github_sessions (session_hash, github_id, login, expires_at) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(sha256_hex(bearer))
    .bind(github_id)
    .bind(login)
    .bind(expires_at)
    .execute(pool.pool())
    .await
    .unwrap();
}

fn service(repo: PgRepositories, github: MockGitHubApi) -> GitHubDeviceFlowService<PgRepositories> {
    GitHubDeviceFlowService::new(repo, Arc::new(github))
        .with_secrets(Arc::new(FixedSecretGenerator))
}

fn activate_spec(role: &str, name: &str) -> DeviceActivateSpec {
    DeviceActivateSpec {
        role: role.to_string(),
        name: name.to_string(),
    }
}

// -------------------------------------------------------------------------
// device/start
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_start_proxies_github_and_maps_errors() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let outcome = svc.device_start().await.expect("start");
    assert_eq!(outcome.device_code, "dev-code");
    assert_eq!(outcome.user_code, "ABCD-1234");
    assert_eq!(outcome.expires_in, 900);
    assert_eq!(outcome.interval, 5);

    let disabled = service(
        repo.clone(),
        MockGitHubApi {
            code: Err(GitHubApiError::DeviceFlowDisabled),
            ..Default::default()
        },
    );
    let err = disabled.device_start().await.unwrap_err();
    assert!(matches!(err, DomainError::BadRequest(_)));
    assert_eq!(err.to_string(), "Enable Device Flow in the Host GitHub App");

    let down = service(
        repo,
        MockGitHubApi {
            code: Err(GitHubApiError::Unavailable),
            ..Default::default()
        },
    );
    assert!(matches!(
        down.device_start().await.unwrap_err(),
        DomainError::ServiceUnavailable(_)
    ));
    cleanup.finish().await;
}

// -------------------------------------------------------------------------
// device/poll
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_poll_passes_pending_and_slow_down_through() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Pending);
    let svc = service(repo.clone(), github);
    assert_eq!(
        svc.device_poll("dev-code", 1000.0).await.expect("poll"),
        DevicePollOutcome::Pending
    );

    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::SlowDown);
    let svc = service(repo, github);
    assert_eq!(
        svc.device_poll("dev-code", 1000.0).await.expect("poll"),
        DevicePollOutcome::SlowDown
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn device_poll_denied_maps_to_forbidden() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = service(repo, MockGitHubApi::approved());
    let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
    assert_eq!(err.to_string(), "GitHub authorization expired or denied");
    cleanup.finish().await;
}

#[tokio::test]
async fn device_poll_approved_issues_setup_session() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Token("gh-token".into()));
    let svc = service(repo, github);
    let outcome = svc.device_poll("dev-code", 1000.0).await.expect("poll");
    let DevicePollOutcome::Approved {
        setup_token,
        device_token_version,
    } = outcome
    else {
        panic!("expected approved, got {outcome:?}");
    };
    assert!(setup_token.starts_with(GITHUB_SETUP_TOKEN_PREFIX));
    assert_eq!(device_token_version, GITHUB_DEVICE_TOKEN_VERSION);
    // Session stored under the digest only, expiring at now + 900.
    let stored: (i64, String, f64) = sqlx::query_as(
        "SELECT github_id, login, expires_at FROM github_sessions WHERE session_hash = $1",
    )
    .bind(sha256_hex(&setup_token))
    .fetch_one(pool.pool())
    .await
    .expect("session row");
    assert_eq!(stored.0, 42);
    assert_eq!(stored.1, "octo");
    assert!((stored.2 - 1900.0).abs() < 1e-9);
    // Plaintext setup token never lands in storage.
    let plaintext_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM github_sessions WHERE session_hash = $1")
            .bind(&setup_token)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(plaintext_count, 0);
    cleanup.finish().await;
}

#[tokio::test]
async fn device_poll_rejects_bad_codes_and_profiles() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = service(repo.clone(), MockGitHubApi::approved());
    let long = "x".repeat(513);
    for bad in ["", "   ", long.as_str()] {
        let err = svc.device_poll(bad, 1000.0).await.unwrap_err();
        assert!(matches!(err, DomainError::BadRequest(_)), "{bad:?}");
        assert_eq!(err.to_string(), "invalid device_code (maximum 512 bytes)");
    }
    let mut github = MockGitHubApi::approved();
    github
        .exchanges
        .lock()
        .unwrap()
        .push_back(GitHubTokenExchange::Token("t".into()));
    github.profile = Err(GitHubApiError::InvalidProfile);
    let svc = service(repo, github);
    let err = svc.device_poll("dev-code", 1000.0).await.unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
    assert_eq!(err.to_string(), "invalid GitHub profile");
    cleanup.finish().await;
}

// -------------------------------------------------------------------------
// device/activate
// -------------------------------------------------------------------------

#[tokio::test]
async fn device_activate_enrolls_and_is_single_use() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let svc = service(repo, MockGitHubApi::approved());
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;
    let issued = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1500.0)
        .await
        .expect("activate");
    let entry = issued.get("prover").expect("issued prover");
    // Token equals the client-side derivation (golden formula).
    assert_eq!(entry.token, enrollment_token(&bearer, "prover", "laptop"));
    assert_eq!(entry.member_id, "Ada");
    assert_eq!(entry.role, "prover");
    // Storage holds the digest only.
    let rows: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM github_devices")
        .fetch_all(pool.pool())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], sha256_hex(&entry.token));
    assert_ne!(rows[0], entry.token);
    // Audit recorded authorize_device.
    let audits: Vec<(String, String)> =
        sqlx::query_as("SELECT actor, action FROM github_audit ORDER BY id")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "Ada");
    assert_eq!(audits[0].1, "authorize_device");
    // Setup session deleted (single use).
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_sessions")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 0);
    // Second activate with the same bearer fails closed.
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1501.0)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Forbidden(_)));
    cleanup.finish().await;
}

#[tokio::test]
async fn device_activate_gates_bad_bearers_counts_and_roles() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let svc = service(repo, MockGitHubApi::approved());
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;

    // Wrong prefix → 403 before anything else.
    let err = svc
        .activate_devices("pm_web_x", &[activate_spec("prover", "laptop")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "device sign-in required");
    // Count gate.
    for count in [0usize, 4] {
        let specs: Vec<_> = (0..count)
            .map(|i| activate_spec("prover", &format!("d{i}")))
            .collect();
        let err = svc
            .activate_devices(&bearer, &specs, 1500.0)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "select one to three device roles");
    }
    // Role not granted (member has only "prover").
    let err = svc
        .activate_devices(&bearer, &[activate_spec("planner", "laptop")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
    // Duplicate role.
    let err = svc
        .activate_devices(
            &bearer,
            &[activate_spec("prover", "a"), activate_spec("prover", "b")],
            1500.0,
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "duplicate device role");
    // Name shape.
    let long = "x".repeat(129);
    for bad in ["", "  ", long.as_str()] {
        let err = svc
            .activate_devices(&bearer, &[activate_spec("prover", bad)], 1500.0)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "invalid device name (maximum 128 bytes)");
    }
    // Non-printable name → 403 (Python isprintable failure).
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "bad\u{7}name")], 1500.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
    // No writes happened for any rejected request.
    let devices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_devices")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(devices, 0);
    // Session still alive (no rejection consumed it).
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_sessions")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(sessions, 1);
    cleanup.finish().await;
}

#[tokio::test]
async fn device_activate_missing_or_unbound_session_is_role_gate_403() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let svc = service(repo, MockGitHubApi::approved());
    // No session at all.
    let err = svc
        .activate_devices(
            &setup_bearer(),
            &[activate_spec("prover", "laptop")],
            1000.0,
        )
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );

    // Session without a member row (unbound GitHub user).
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 99, "stranger", 2000.0).await;
    let err = svc
        .activate_devices(&bearer, &[activate_spec("prover", "laptop")], 1000.0)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "team membership does not grant the selected role"
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn device_activate_verifier_exclusion_and_replacement_release() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["admin"]).await;
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;
    // Pre-existing trusted_verifier device for the same name, plus an
    // instance bound to its token and a leased node held by that instance
    // (must be fenced and released on replacement).
    let old_token = enrollment_token("pm_setup_previous", "trusted_verifier", "gpu");
    let old_hash = sha256_hex(&old_token);
    sqlx::query(
        "INSERT INTO github_devices (id, github_id, name, role, token_hash) \
         VALUES (1, 42, 'gpu', 'trusted_verifier', $1)",
    )
    .bind(&old_hash)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO prover_instances \
         (member_id, slot, agent_id, enabled, session_hash, issuer_hash, last_seen_at) \
         VALUES ('Ada', 1, 'Ada:prover-1-abcd', 1, 'inst-session', $1, 10.0)",
    )
    .bind(&old_hash)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tasks (task_id, module_name, frozen_statement, imports, backend) \
         VALUES ('dev-task', 'Example', 'True', '[]', 'mock')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes \
         (node_id, task_id, statement, imports, status, claimed_by, lease_expires_at) \
         VALUES ('dev-node', 'dev-task', 'True', '[]', 'LEASED', 'Ada:prover-1-abcd', 2500.0)",
    )
    .execute(pool.pool())
    .await
    .unwrap();

    let svc = service(repo, MockGitHubApi::approved());
    // Enroll trusted_verifier on "gpu": the old trusted_verifier token is
    // replaced in place (same row id) and its instance is fenced.
    let issued = svc
        .activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
        .await
        .expect("activate");
    let devices: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, role, token_hash FROM github_devices ORDER BY id")
            .fetch_all(pool.pool())
            .await
            .unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].0, 1, "replacement keeps the device row id");
    assert_eq!(devices[0].1, "trusted_verifier");
    assert_eq!(devices[0].2, sha256_hex(&issued["trusted_verifier"].token));
    assert_ne!(devices[0].2, old_hash);

    let (issuer_hash, session_hash): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT issuer_hash, session_hash FROM prover_instances \
         WHERE member_id = 'Ada' AND slot = 1",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(issuer_hash, None);
    assert_eq!(session_hash, None);

    let (node_status, claimed_by): (String, Option<String>) =
        sqlx::query_as("SELECT status, claimed_by FROM nodes WHERE node_id = 'dev-node'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(node_status, "OPEN");
    assert_eq!(claimed_by, None);
    cleanup.finish().await;
}

#[tokio::test]
async fn device_activate_deletes_opposite_verifier_device() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["admin"]).await;
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;
    // Opposite verifier device for the same name exists.
    sqlx::query(
        "INSERT INTO github_devices (id, github_id, name, role, token_hash) \
         VALUES (7, 42, 'gpu', 'draft_verifier', 'old-draft')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let svc = service(repo, MockGitHubApi::approved());
    svc.activate_devices(&bearer, &[activate_spec("trusted_verifier", "gpu")], 1500.0)
        .await
        .expect("activate");
    let roles: Vec<String> = sqlx::query_scalar("SELECT role FROM github_devices")
        .fetch_all(pool.pool())
        .await
        .unwrap();
    assert_eq!(roles, vec!["trusted_verifier".to_string()]);
    cleanup.finish().await;
}

#[tokio::test]
async fn device_activate_rejects_two_verifier_roles_in_one_call() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["admin"]).await;
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;
    let svc = service(repo, MockGitHubApi::approved());
    let err = svc
        .activate_devices(
            &bearer,
            &[
                activate_spec("trusted_verifier", "gpu"),
                activate_spec("draft_verifier", "cpu"),
            ],
            1500.0,
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "duplicate device role");
    cleanup.finish().await;
}

// -------------------------------------------------------------------------
// account read + device identity
// -------------------------------------------------------------------------

#[tokio::test]
async fn account_revoke_is_web_only_and_scoped_to_the_owner() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let svc = service(repo.clone(), MockGitHubApi::approved());
    for token in ["pm_web_test", "pm_setup_test"] {
        seed_session(&pool, token, 42, "octo", 2000.).await;
    }
    repo.create_github_device(42, "desk", "prover", "hash")
        .await
        .unwrap();
    repo.create_github_device(43, "other", "prover", "other")
        .await
        .unwrap();
    for body in [
        json!({"revoke_device":false}),
        json!({"revoke_device":1.5}),
        json!({"revoke_device":1,"token":"x"}),
    ] {
        assert!(matches!(
            svc.account("pm_web_test", body, 100.).await,
            Err(DomainError::BadRequest(_))
        ));
    }
    let revoke = json!({"revoke_device":1});
    assert!(svc
        .account("pm_setup_test", revoke.clone(), 100.)
        .await
        .is_err());
    assert!(matches!(
        svc.account("pm_web_test", json!({"revoke_device":2}), 100.)
            .await,
        Err(DomainError::NotFound(_))
    ));
    assert!(svc.device_identity("hash").await.unwrap().is_some());
    assert!(svc
        .account("pm_web_test", revoke, 100.)
        .await
        .unwrap()
        .devices
        .is_empty());
    assert!(svc.device_identity("hash").await.unwrap().is_none());
    let audit_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_audit")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(audit_count, 1);
    let other_device: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_devices WHERE id = 2")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(other_device, 1);
    cleanup.finish().await;
}

#[tokio::test]
async fn account_migration_rechecks_deadline_and_preserves_failed_request() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_session(&pool, "pm_setup_test", 42, "octo", 2000.).await;
    let svc = service(repo, MockGitHubApi::approved()).with_account_config(
        BTreeMap::from([
            (
                sha256_hex("legacy"),
                ("Ada".into(), vec!["trusted_verifier".into()]),
            ),
            (
                sha256_hex("privileged"),
                ("Root".into(), vec!["admin".into()]),
            ),
        ]),
        90.,
    );
    for token in ["privileged", "unknown"] {
        assert!(matches!(
            svc.account("pm_setup_test", json!({"token":token}), 100.)
                .await,
            Err(DomainError::Forbidden(_))
        ));
    }
    let result = svc
        .account("pm_setup_test", json!({"token":"legacy"}), 100.)
        .await
        .unwrap();
    assert_eq!(result.pending.as_deref(), Some("Ada"));
    let view = svc.manage("Admin", "", json!({}), 100.).await.unwrap();
    let request = &view["requests"][0];
    assert_eq!(request["roles"], r#"["draft_verifier"]"#);
    assert!(request.get("credential_hash").is_none());

    sqlx::query(
        "INSERT INTO github_policy (singleton, legacy_deadline) VALUES (1, 101.0) \
         ON CONFLICT (singleton) DO UPDATE SET legacy_deadline = EXCLUDED.legacy_deadline",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let review =
        |action: &str| json!({"action":action,"github_id":42,"request_id":request["request_id"]});
    assert!(matches!(
        svc.manage("Admin", "", review("approve"), 101.).await,
        Err(DomainError::Forbidden(_))
    ));
    assert_eq!(
        svc.manage("Admin", "", review("reject"), 102.)
            .await
            .unwrap()["requests"],
        json!([])
    );
    cleanup.finish().await;
}

#[tokio::test]
async fn account_read_returns_session_view() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 2000.0).await;
    sqlx::query(
        "INSERT INTO github_requests \
         (github_id, login, member_id, credential_hash, requested_at, request_id, roles) \
         VALUES (42, 'octo', 'Pending', 'cred', 1000.0, 'req-42', '[\"prover\"]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO github_devices (id, github_id, name, role, token_hash) \
         VALUES (3, 42, 'laptop', 'prover', 'h')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let svc = service(repo, MockGitHubApi::approved());
    let account = svc.account_read(&bearer, 1500.0).await.expect("read");
    assert_eq!(account.github_id, 42);
    assert_eq!(account.login, "octo");
    assert_eq!(account.member_id.as_deref(), Some("Ada"));
    assert_eq!(account.roles, vec!["prover"]);
    assert_eq!(account.pending.as_deref(), Some("Pending"));
    assert_eq!(account.devices.len(), 1);
    cleanup.finish().await;
}

#[tokio::test]
async fn account_read_expired_and_removed_membership() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let svc = service(repo, MockGitHubApi::approved());
    // Unknown bearer.
    let err = svc.account_read(&setup_bearer(), 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "GitHub session expired");
    // Expired session row.
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 42, "octo", 1000.0).await;
    let err = svc.account_read(&bearer, 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "GitHub session expired");
    // Member with empty roles.
    let bearer2 = format!("{bearer}x");
    seed_member(&pool, 43, "ex", "Ex", &[]).await;
    seed_session(&pool, &bearer2, 43, "ex", 2000.0).await;
    let err = svc.account_read(&bearer2, 1500.0).await.unwrap_err();
    assert_eq!(err.to_string(), "team membership was removed");
    cleanup.finish().await;
}

#[tokio::test]
async fn account_read_unbound_member_is_allowed() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let bearer = setup_bearer();
    seed_session(&pool, &bearer, 99, "stranger", 2000.0).await;
    let svc = service(repo, MockGitHubApi::approved());
    let account = svc.account_read(&bearer, 1500.0).await.expect("read");
    assert_eq!(account.member_id, None);
    assert_eq!(account.pending, None);
    assert!(account.devices.is_empty());
    cleanup.finish().await;
}

#[tokio::test]
async fn device_identity_checks_current_grants() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    seed_ada(&pool, &["prover"]).await;
    let token = enrollment_token("pm_setup_x", "prover", "laptop");
    sqlx::query(
        "INSERT INTO github_devices (id, github_id, name, role, token_hash) \
         VALUES (5, 42, 'laptop', 'prover', $1)",
    )
    .bind(sha256_hex(&token))
    .execute(pool.pool())
    .await
    .unwrap();
    let svc = service(repo, MockGitHubApi::approved());
    let identity = svc
        .device_identity(&sha256_hex(&token))
        .await
        .expect("identity");
    assert_eq!(identity, Some(("prover".to_string(), "Ada".to_string())));
    // Unknown hash.
    assert_eq!(
        svc.device_identity(&sha256_hex("nope"))
            .await
            .expect("identity"),
        None
    );
    // Role removed from the member's grants → device stops authenticating.
    sqlx::query("UPDATE github_members SET roles = '[\"draft_verifier\"]' WHERE github_id = 42")
        .execute(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        svc.device_identity(&sha256_hex(&token))
            .await
            .expect("identity"),
        None
    );
    cleanup.finish().await;
}
