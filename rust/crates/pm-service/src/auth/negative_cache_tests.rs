use super::*;
use async_trait::async_trait;
use pm_domain::{GitHubMemberRecord, GitHubSessionRecord, MemberTokenRecord, ProverInstanceRecord};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct ControlledState {
    member_tokens: HashMap<String, MemberTokenLookup>,
    web_sessions: HashMap<String, GitHubSessionRecord>,
    instances: HashMap<String, ProverInstanceRecord>,
    fail_with_db_error: bool,
}

#[derive(Clone, Default)]
struct ControlledAuthRepo {
    state: Arc<Mutex<ControlledState>>,
    member_token_calls: Arc<AtomicUsize>,
    web_session_calls: Arc<AtomicUsize>,
    instance_calls: Arc<AtomicUsize>,
}

impl ControlledAuthRepo {
    fn active_pat(member_id: &str, roles: &[&str]) -> MemberTokenLookup {
        MemberTokenLookup::Active(MemberTokenRecord {
            token_id: "pat_1".into(),
            member_id: member_id.into(),
            role: roles.first().copied().unwrap_or_default().into(),
            roles: roles.iter().map(|r| (*r).to_string()).collect(),
            label: "test".into(),
            created_at: 1.0,
            expires_at: None,
            last_used_at: None,
        })
    }
}

#[async_trait]
impl AuthRepository for ControlledAuthRepo {
    async fn member_token(
        &self,
        token_hash: &str,
        now: f64,
    ) -> Result<Option<MemberTokenRecord>, DataError> {
        match self.member_token_lookup(token_hash, now).await? {
            MemberTokenLookup::Active(rec) => Ok(Some(rec)),
            MemberTokenLookup::PermanentlyInvalid | MemberTokenLookup::MemberDisabled => Ok(None),
        }
    }

    async fn member_token_lookup(
        &self,
        token_hash: &str,
        _now: f64,
    ) -> Result<MemberTokenLookup, DataError> {
        self.member_token_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.state.lock().unwrap();
        if guard.fail_with_db_error {
            return Err(DataError::Unavailable("pg unavailable".into()));
        }
        Ok(guard
            .member_tokens
            .get(token_hash)
            .cloned()
            .unwrap_or(MemberTokenLookup::PermanentlyInvalid))
    }

    async fn github_member(
        &self,
        _member_id: &str,
    ) -> Result<Option<GitHubMemberRecord>, DataError> {
        Ok(None)
    }

    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        self.web_session_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.state.lock().unwrap();
        if guard.fail_with_db_error {
            return Err(DataError::Unavailable("pg unavailable".into()));
        }
        Ok(guard
            .web_sessions
            .get(session_hash)
            .filter(|s| s.expires_at > now)
            .cloned())
    }

    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError> {
        self.instance_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.state.lock().unwrap();
        if guard.fail_with_db_error {
            return Err(DataError::Unavailable("pg unavailable".into()));
        }
        Ok(guard.instances.get(session_hash).cloned())
    }
}

#[tokio::test]
async fn repeated_invalid_member_tokens_hit_negative_cache_and_spare_db() {
    let repo = ControlledAuthRepo::default();
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default());

    for bad in ["pmt_revoked_or_unknown", "legacy_unknown_bearer_token"] {
        let before = repo.member_token_calls.load(Ordering::SeqCst);
        assert!(matches!(
            svc.resolve_identity(Credentials::Bearer(bad), 1_000.0)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
        assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), before + 1);

        // Subsequent hits within 30s TTL must return 401 without touching DB.
        for offset in [0.5, 5.0, 29.5] {
            assert!(matches!(
                svc.resolve_identity(Credentials::Bearer(bad), 1_000.0 + offset)
                    .await,
                Err(DomainError::Unauthorized(_))
            ));
        }
        assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), before + 1);

        // Once TTL expires, the service re-queries DB.
        assert!(matches!(
            svc.resolve_identity(Credentials::Bearer(bad), 1_031.0)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
        assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), before + 2);
    }
}

#[tokio::test]
async fn member_disabled_is_never_negative_cached_so_role_restoration_is_immediate() {
    let repo = ControlledAuthRepo::default();
    let token = "pmt_temporarily_disabled_member";
    let hash = sha256_bearer(token);
    repo.state
        .lock()
        .unwrap()
        .member_tokens
        .insert(hash.clone(), MemberTokenLookup::MemberDisabled);
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default());

    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(token), 100.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 1);

    // Admin restores roles immediately -> next call succeeds at 0ms.
    repo.state
        .lock()
        .unwrap()
        .member_tokens
        .insert(hash, ControlledAuthRepo::active_pat("ada", &["prover"]));
    let ctx = svc
        .resolve_identity(Credentials::Bearer(token), 100.1)
        .await
        .expect("restored member must authenticate immediately");
    assert_eq!(ctx.member_id.as_deref(), Some("ada"));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn active_pat_revocation_is_immediate_and_never_positively_cached() {
    let repo = ControlledAuthRepo::default();
    let token = "pmt_live_then_revoked";
    let hash = sha256_bearer(token);
    repo.state.lock().unwrap().member_tokens.insert(
        hash.clone(),
        ControlledAuthRepo::active_pat("ada", &["prover"]),
    );
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default());

    assert!(svc
        .resolve_identity(Credentials::Bearer(token), 200.0)
        .await
        .is_ok());
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 1);

    // Revoke immediately: next request MUST see 401 with zero grace window.
    repo.state
        .lock()
        .unwrap()
        .member_tokens
        .insert(hash, MemberTokenLookup::PermanentlyInvalid);
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(token), 200.1)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 2);

    // Further retries on the revoked PAT now hit the negative cache.
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(token), 201.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn db_errors_are_never_negative_cached() {
    let repo = ControlledAuthRepo::default();
    let token = "pmt_transient_db_outage";
    let hash = sha256_bearer(token);
    {
        let mut st = repo.state.lock().unwrap();
        st.fail_with_db_error = true;
        st.member_tokens
            .insert(hash, ControlledAuthRepo::active_pat("ada", &["prover"]));
    }
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default());

    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(token), 300.0)
            .await,
        Err(DomainError::ServiceUnavailable(_))
    ));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 1);

    repo.state.lock().unwrap().fail_with_db_error = false;
    let ctx = svc
        .resolve_identity(Credentials::Bearer(token), 300.5)
        .await
        .expect("token must succeed immediately once DB recovers");
    assert_eq!(ctx.member_id.as_deref(), Some("ada"));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn web_session_negative_caches_missing_or_expired_but_not_disabled_member() {
    let repo = ControlledAuthRepo::default();
    let svc = AuthService::new(
        repo.clone(),
        StaticTokenConfig {
            github_login: true,
            ..Default::default()
        },
    );

    // Missing / expired pm_web_ session is negative-cached.
    let missing = "pm_web_missing_session";
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(missing), 500.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(missing), 505.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.web_session_calls.load(Ordering::SeqCst), 1);

    // Active session belonging to a temporarily disabled member (roles = []) is NOT negative-cached.
    let disabled = "pm_web_disabled_member_session";
    let disabled_hash = sha256_bearer(disabled);
    repo.state.lock().unwrap().web_sessions.insert(
        disabled_hash.clone(),
        GitHubSessionRecord {
            github_id: 42,
            login: "ada".into(),
            expires_at: 9_999.0,
            member: Some(GitHubMemberRecord {
                github_id: 42,
                login: "ada".into(),
                member_id: "ada".into(),
                roles: vec![],
                joined_at: 1.0,
            }),
        },
    );
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(disabled), 500.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.web_session_calls.load(Ordering::SeqCst), 2);

    // Restore roles -> immediate success at 0ms.
    repo.state
        .lock()
        .unwrap()
        .web_sessions
        .get_mut(&disabled_hash)
        .unwrap()
        .member
        .as_mut()
        .unwrap()
        .roles = vec!["prover".into()];
    let ctx = svc
        .resolve_identity(Credentials::Bearer(disabled), 500.1)
        .await
        .expect("restored web member must succeed immediately");
    assert_eq!(ctx.member_id.as_deref(), Some("ada"));
    assert_eq!(repo.web_session_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn prover_instance_negative_caches_missing_hash_only_and_not_disabled_slot() {
    let repo = ControlledAuthRepo::default();
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default());

    // Missing pm_inst_ session_hash is negative-cached for 15s.
    let missing = "pm_inst_unknown_session";
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(missing), 700.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(missing), 710.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.instance_calls.load(Ordering::SeqCst), 1);
    // Expires after 15s.
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer(missing), 716.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.instance_calls.load(Ordering::SeqCst), 2);

    // Existing row with enabled == false MUST NOT be negative-cached; re-enabling takes effect immediately.
    let inst = "pm_agent_disabled_then_enabled";
    let inst_hash = sha256_bearer(inst);
    let issuer_hash = "issuer-hash-1".to_string();
    {
        let mut st = repo.state.lock().unwrap();
        st.member_tokens.insert(
            issuer_hash.clone(),
            ControlledAuthRepo::active_pat("ada", &["prover"]),
        );
        st.instances.insert(
            inst_hash.clone(),
            ProverInstanceRecord {
                member_id: "ada".into(),
                slot: 1,
                agent_id: "ada:prover-1".into(),
                enabled: false,
                issuer_hash: Some(issuer_hash),
                last_seen_at: Some(695.0),
            },
        );
    }
    let ctx1 = svc
        .resolve_identity(Credentials::Bearer(inst), 700.0)
        .await
        .expect("disabled instance still resolves with instance_enabled=false");
    assert_eq!(ctx1.instance_enabled, Some(false));

    repo.state
        .lock()
        .unwrap()
        .instances
        .get_mut(&inst_hash)
        .unwrap()
        .enabled = true;
    let ctx2 = svc
        .resolve_identity(Credentials::Bearer(inst), 700.1)
        .await
        .expect("re-enabled instance reflects enabled=true immediately");
    assert_eq!(ctx2.instance_enabled, Some(true));
}

#[tokio::test]
async fn negative_cache_evicts_bounded_and_expires_after_wall_ttl() {
    let repo = ControlledAuthRepo::default();
    let svc = AuthService::new(repo.clone(), StaticTokenConfig::default())
        .with_negative_cache(3, Duration::from_millis(25));

    for i in 0..10 {
        let tok = format!("pmt_flood_{i}");
        assert!(matches!(
            svc.resolve_identity(Credentials::Bearer(&tok), 1_000.0)
                .await,
            Err(DomainError::Unauthorized(_))
        ));
    }
    assert!(svc.negative_cache.len() <= 3);

    // Wait past real-time TTL (25ms) -> re-queries DB even at identical logical `now`.
    let before = repo.member_token_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(matches!(
        svc.resolve_identity(Credentials::Bearer("pmt_flood_9"), 1_000.0)
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    assert_eq!(repo.member_token_calls.load(Ordering::SeqCst), before + 1);
}
