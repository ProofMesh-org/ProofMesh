use super::*;

struct MaintenanceAccount {
    enabled: std::sync::atomic::AtomicBool,
    /// Artificial delay for `maintenance_enabled` (stale-probe test).
    delay_ms: std::sync::atomic::AtomicU64,
    /// When set, `maintenance_enabled` fails like an unavailable DB.
    fail: std::sync::atomic::AtomicBool,
    /// Artificial post-commit delay in `set_maintenance` (reverse-order test).
    set_delay_ms: std::sync::atomic::AtomicU64,
    /// Number of database probes served (`maintenance_enabled` calls).
    probes: std::sync::atomic::AtomicU64,
}

impl Default for MaintenanceAccount {
    fn default() -> Self {
        Self {
            enabled: std::sync::atomic::AtomicBool::new(false),
            delay_ms: std::sync::atomic::AtomicU64::new(0),
            fail: std::sync::atomic::AtomicBool::new(false),
            set_delay_ms: std::sync::atomic::AtomicU64::new(0),
            probes: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

#[async_trait::async_trait]
impl AccountControlService for MaintenanceAccount {
    async fn redeem_invite(
        &self,
        _input: pm_domain::RedeemInviteInput,
        _now: f64,
    ) -> Result<pm_domain::RedeemedToken, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_snapshot(
        &self,
        _auth: &AuthContext,
        _activity: bool,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_configure(
        &self,
        _auth: &AuthContext,
        _cmd: pm_domain::ProverConfigureCommand,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_attach(
        &self,
        _auth: &AuthContext,
        _issuer_token: &str,
        _slot: i32,
        _now: f64,
    ) -> Result<pm_domain::ProverAttachResult, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_revoke(
        &self,
        _auth: &AuthContext,
        _agent_id: &str,
        _access_id: &str,
        _now: f64,
    ) -> Result<pm_domain::ProverInstancesSnapshot, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn prover_pulse(
        &self,
        _session_token: &str,
        _disconnect: bool,
        _now: f64,
    ) -> Result<pm_domain::ProverPulseResult, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn list_invites(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<pm_domain::InviteRecord>, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn create_invite(
        &self,
        _auth: &AuthContext,
        _input: pm_domain::CreateInviteInput,
        _now: f64,
    ) -> Result<pm_domain::CreatedInvite, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn revoke_invite(
        &self,
        _auth: &AuthContext,
        _invite_id: &str,
        _now: f64,
    ) -> Result<pm_domain::InviteRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn list_member_tokens(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<Vec<pm_domain::AdminMemberTokenRecord>, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn revoke_member_token(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _now: f64,
    ) -> Result<pm_domain::AdminMemberTokenRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn set_member_token_trusted(
        &self,
        _auth: &AuthContext,
        _token_id: &str,
        _trusted: bool,
        _now: f64,
    ) -> Result<pm_domain::AdminMemberTokenRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn promote_github_verifier(
        &self,
        _auth: &AuthContext,
        _input: &pm_domain::PromoteGitHubVerifier,
        _now: f64,
    ) -> Result<u64, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn publish_notice(
        &self,
        _auth: &AuthContext,
        _input: pm_domain::PublishNoticeInput,
        _now: f64,
    ) -> Result<pm_domain::SiteNoticeRecord, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn revoke_notice(
        &self,
        _auth: &AuthContext,
        _notice_id: i64,
        _now: f64,
    ) -> Result<i64, DomainError> {
        Err(DomainError::ServiceUnavailable("unwired".into()))
    }

    async fn set_maintenance(
        &self,
        _auth: &AuthContext,
        enabled: bool,
        now: f64,
    ) -> Result<pm_domain::MaintenanceState, DomainError> {
        use std::sync::atomic::Ordering;
        self.enabled.store(enabled, Ordering::SeqCst);
        // Simulate a commit that is durable while the handler is paused
        // before it updates the process cache.
        let delay = self.set_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        Ok(pm_domain::MaintenanceState {
            enabled,
            updated_at: now,
        })
    }

    async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        use std::sync::atomic::Ordering;
        self.probes.fetch_add(1, Ordering::SeqCst);
        // Read the value before sleeping: this models an in-flight probe
        // that observed the pre-toggle state.
        let value = self.enabled.load(Ordering::SeqCst);
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        if self.fail.load(Ordering::SeqCst) {
            return Err(DomainError::ServiceUnavailable(
                "maintenance probe failed".into(),
            ));
        }
        Ok(value)
    }
}

#[tokio::test]
async fn maintenance_gate_blocks_native_routes_until_admin_restores() {
    let account = Arc::new(MaintenanceAccount::default());
    let app = build_router(state_with(&RouteGroup::ALL).with_account_service(account.clone()));

    // Normal state: health works with a member credential.
    let (status, _, _) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);

    // Admin turns maintenance on: 200 and the gate cache updates.
    let enable = Request::builder()
        .method("POST")
        .uri("/api/admin/maintenance")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"enabled":true}"#))
        .unwrap();
    let (status, _, _) = call(app.clone(), enable).await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.enabled.load(std::sync::atomic::Ordering::SeqCst));

    // Every un-exempted endpoint now answers 503 host_maintenance.
    for uri in ["/api/health", "/api/runtime", "/api/cluster/live"] {
        let (status, _, body) = call(app.clone(), request_with_token(uri, "member")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        let payload = json(&body);
        assert_eq!(payload["error"], "host_maintenance", "{uri}");
    }
    let mcp = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (status, _, body) = call(app.clone(), mcp).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");

    // The admin toggle itself stays reachable while maintenance is on.
    let disable = Request::builder()
        .method("POST")
        .uri("/api/admin/maintenance")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"enabled":false}"#))
        .unwrap();
    let (status, _, _) = call(app.clone(), disable).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!account.enabled.load(std::sync::atomic::Ordering::SeqCst));

    // After restore health answers 200 again.
    let (status, _, _) = call(app, request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
}

fn maintenance_enable_request(enabled: bool) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/admin/maintenance")
        .header(header::AUTHORIZATION, "Bearer admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(r#"{{"enabled":{enabled}}}"#)))
        .unwrap()
}

#[tokio::test]
async fn stale_inflight_maintenance_probe_cannot_reopen_gate() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    let mut state = state_with(&RouteGroup::ALL).with_account_service(account.clone());
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(5),
    ));
    let app = build_router(state);

    // First health request starts a slow probe that observed `false`.
    account.delay_ms.store(200, Ordering::SeqCst);
    let slow_app = app.clone();
    let slow =
        tokio::spawn(
            async move { call(slow_app, request_with_token("/api/health", "member")).await },
        );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Admin enables maintenance while the probe is in flight.
    let (status, _, _) = call(app.clone(), maintenance_enable_request(true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.enabled.load(Ordering::SeqCst));

    // The stale probe result (`false`) must be discarded, not reopen.
    let (slow_status, _, _) = slow.await.expect("slow probe task");
    assert_eq!(slow_status, StatusCode::SERVICE_UNAVAILABLE);
    account.delay_ms.store(0, Ordering::SeqCst);
    let (status, _, body) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");
}

#[tokio::test]
async fn confirmed_maintenance_survives_probe_failure_and_recovers_after_read_off() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    let mut state = state_with(&RouteGroup::ALL).with_account_service(account.clone());
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_millis(30),
    ));
    let app = build_router(state);
    let (status, _, _) = call(app.clone(), maintenance_enable_request(true)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.enabled.load(Ordering::SeqCst));

    // TTL expires while the database is unavailable: the confirmed stop stays on.
    account.fail.store(true, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let (status, _, body) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");

    // Once the DB answers `false` again, the gate reopens after the TTL.
    account.fail.store(false, Ordering::SeqCst);
    account.enabled.store(false, Ordering::SeqCst);
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let (status, _, _) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn maintenance_exemption_is_only_the_native_post_toggle() {
    let account = Arc::new(MaintenanceAccount::default());
    let app = build_router(
        state_with(&RouteGroup::ALL)
            .with_account_service(account.clone())
            .with_fallback(Some(Arc::new(StubFallback))),
    );
    let (status, _, _) = call(app.clone(), maintenance_enable_request(true)).await;
    assert_eq!(status, StatusCode::OK);

    // Non-POST requests on the admin path must be gated (503), not
    // forwarded to the fallback (which answers 418).
    let (status, _, body) = call(
        app.clone(),
        request_with_token("/api/admin/maintenance", "admin"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");
    let delete = Request::builder()
        .method("DELETE")
        .uri("/api/admin/maintenance")
        .header(header::AUTHORIZATION, "Bearer admin")
        .body(Body::empty())
        .unwrap();
    let (status, _, _) = call(app.clone(), delete).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // The native POST toggle still turns maintenance off.
    let (status, _, _) = call(app.clone(), maintenance_enable_request(false)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn maintenance_probe_is_charged_against_the_request_deadline() {
    use std::sync::atomic::Ordering;
    // A confirmed `enabled=true` stays in force when the probe exceeds the
    // request budget: total latency stays bounded by the request timeout.
    let account = Arc::new(MaintenanceAccount::default());
    let mut state = state_with(&RouteGroup::ALL)
        .with_account_service(account.clone())
        .with_timeout(std::time::Duration::from_millis(120));
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::ZERO,
    ));
    let app = build_router(state);
    let (status, _, _) = call(app.clone(), maintenance_enable_request(true)).await;
    assert_eq!(status, StatusCode::OK);
    account.delay_ms.store(600, Ordering::SeqCst);
    account.probes.store(0, Ordering::SeqCst);

    let started = std::time::Instant::now();
    let (status, _, body) = call(app.clone(), request_with_token("/api/health", "member")).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");
    assert!(
        elapsed < std::time::Duration::from_millis(400),
        "probe must share the request budget, took {elapsed:?}"
    );
    assert_eq!(account.probes.load(Ordering::SeqCst), 1);

    // With nothing confirmed yet, a slow probe still cannot extend the
    // request past its timeout; the gate does not invent `enabled=true`.
    let fresh_account = Arc::new(MaintenanceAccount::default());
    fresh_account.delay_ms.store(600, Ordering::SeqCst);
    let mut fresh_state = state_with(&RouteGroup::ALL)
        .with_account_service(fresh_account.clone())
        .with_timeout(std::time::Duration::from_millis(120));
    fresh_state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::ZERO,
    ));
    let fresh_app = build_router(fresh_state);
    let started = std::time::Instant::now();
    let (status, _, body) = call(
        fresh_app.clone(),
        request_with_token("/api/health", "member"),
    )
    .await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_ne!(json(&body)["error"], "host_maintenance");
    assert!(
        elapsed < std::time::Duration::from_millis(400),
        "slow probe must be bounded by the request timeout, took {elapsed:?}"
    );
}

#[tokio::test]
async fn concurrent_cache_misses_share_one_maintenance_probe() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    account.delay_ms.store(80, Ordering::SeqCst);
    let mut state = state_with(&RouteGroup::ALL).with_account_service(account.clone());
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(5),
    ));
    let app = build_router(state);
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            call(app, request_with_token("/api/health", "member")).await
        }));
    }
    for task in tasks {
        let (status, _, _) = task.await.expect("request task");
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(account.probes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_admin_toggles_keep_cache_and_database_in_order() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    let mut state = state_with(&RouteGroup::ALL).with_account_service(account.clone());
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(5),
    ));
    let app = build_router(state);

    // Toggle A (off) commits, then pauses 150ms before its cache update.
    account.set_delay_ms.store(150, Ordering::SeqCst);
    let app_a = app.clone();
    let toggle_a =
        tokio::spawn(async move { call(app_a, maintenance_enable_request(false)).await });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Toggle B (on) arrives while A is paused after its commit. Without
    // serialization B would write `true` to the cache and A would then
    // overwrite it with `false`, contradicting the database.
    account.set_delay_ms.store(0, Ordering::SeqCst);
    let (status_b, _, _) = call(app.clone(), maintenance_enable_request(true)).await;
    assert_eq!(status_b, StatusCode::OK);
    let (status_a, _, _) = toggle_a.await.expect("toggle A task");
    assert_eq!(status_a, StatusCode::OK);

    // Database and cache agree on `enabled=true`: the gate stays closed.
    assert!(account.enabled.load(Ordering::SeqCst));
    let (status, _, body) = call(app.clone(), request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(json(&body)["error"], "host_maintenance");
}

#[tokio::test]
async fn failing_maintenance_probe_backs_off_instead_of_hammering_db() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    account.fail.store(true, Ordering::SeqCst);
    let mut state = state_with(&RouteGroup::ALL).with_account_service(account.clone());
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(5),
    ));
    let app = build_router(state);

    for _ in 0..5 {
        let (status, _, _) = call(app.clone(), request_with_token("/api/health", "member")).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(account.probes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn slow_maintenance_probe_is_clamped_to_probe_limit_even_with_long_route_timeout() {
    use std::sync::atomic::Ordering;
    let account = Arc::new(MaintenanceAccount::default());
    account.delay_ms.store(5_000, Ordering::SeqCst);
    let mut state = state_with(&RouteGroup::ALL)
        .with_account_service(account.clone())
        .with_timeout(std::time::Duration::from_secs(30));
    state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(5),
    ));
    let app = build_router(state);

    let started = std::time::Instant::now();
    let (status, _, _) = call(app, request_with_token("/api/health", "member")).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::OK);
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "probe must be clamped to PROBE_LIMIT, took {elapsed:?}"
    );
    assert_eq!(account.probes.load(Ordering::SeqCst), 1);
}
