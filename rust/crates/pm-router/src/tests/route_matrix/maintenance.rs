use super::*;

#[async_trait::async_trait]
impl AccountControlService for MaintenanceAccount {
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
        self.enabled.store(enabled, Ordering::SeqCst);
        Ok(pm_domain::MaintenanceState {
            enabled,
            updated_at: now,
        })
    }

    async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        Ok(self.enabled.load(Ordering::SeqCst))
    }

    async fn quarantine_verifier_worker(
        &self,
        _worker_id: &str,
        member_id: Option<&str>,
        _reason: &str,
        _now: f64,
    ) -> Result<usize, DomainError> {
        *self
            .last_quarantined_member
            .lock()
            .expect("quarantine test lock") = member_id.map(str::to_string);
        Ok(1)
    }
}

pub(super) async fn check_admin_toggle() {
    let account = Arc::new(MaintenanceAccount::default());
    let mut app_state = full_wired_state(&RouteGroup::ALL).with_account_service(account.clone());
    app_state.maintenance_gate = Arc::new(middleware::MaintenanceGate::with_ttl(
        std::time::Duration::from_secs(30),
    ));
    let app = build_router(app_state);

    // Enable maintenance via the exempt admin POST toggle.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("admin"),
            json!({"enabled": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(account.enabled.load(Ordering::SeqCst));

    // Every route group (including public reads, admin reads, MCP, verifiers,
    // projects, topic adapters, and non-POST /api/admin/maintenance)
    // must return 503 host_maintenance.
    let blocked_requests = [
        (
            "GET /api/health",
            request_with_token("/api/health", "admin"),
        ),
        ("GET /api/runtime", request("/api/runtime")),
        ("GET /api/web/bootstrap", request("/api/web/bootstrap")),
        (
            "GET /api/cluster/live",
            request("/api/cluster/live?public=1"),
        ),
        ("GET /api/tasks", request_with_token("/api/tasks", "member")),
        ("GET /metrics", request_with_token("/metrics", "admin")),
        (
            "GET /api/verifiers",
            request_with_token("/api/verifiers", "member"),
        ),
        ("POST /mcp", post_json("/mcp", Some("member"), json!({}))),
        (
            "POST /api/tasks",
            post_json("/api/tasks", Some("named-planner"), json!({})),
        ),
        (
            "GET /api/v4/projects",
            request_with_token("/api/v4/projects", "member"),
        ),
        (
            "GET /api/tasks/demo/credits",
            request_with_token("/api/tasks/demo/credits", "member"),
        ),
        (
            "GET /api/admin/tokens",
            request_with_token("/api/admin/tokens", "admin"),
        ),
        (
            "GET /api/admin/overview",
            request_with_token("/api/admin/overview", "admin"),
        ),
        (
            "GET /api/admin/nodes/n",
            request_with_token("/api/admin/nodes/n", "admin"),
        ),
        (
            "POST /api/admin/nodes/n/contributor",
            post_json("/api/admin/nodes/n/contributor", Some("admin"), json!({})),
        ),
        (
            "GET /api/admin/maintenance",
            request_with_token("/api/admin/maintenance", "admin"),
        ),
    ];
    for (label, req) in blocked_requests {
        let (status, _, body) = call(app.clone(), req).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance must block {label}"
        );
        assert_eq!(json(&body)["error"], "host_maintenance", "{label}");
    }

    // Non-admin callers still cannot toggle maintenance off.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("member"),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin disables maintenance -> normal routes recover immediately.
    let (status, _, _) = call(
        app.clone(),
        post_json(
            "/api/admin/maintenance",
            Some("admin"),
            json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!account.enabled.load(Ordering::SeqCst));

    let (status, _, _) = call(app, request_with_token("/api/health", "member")).await;
    assert_eq!(status, StatusCode::OK);
}
