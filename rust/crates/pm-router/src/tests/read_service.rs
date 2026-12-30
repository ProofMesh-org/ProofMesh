struct StubService {
    runtime_result: Result<RuntimeInfo, DomainError>,
    live_error: Option<DomainError>,
}

fn context(member: Option<&str>, role: &str) -> AuthContext {
    AuthContext {
        member_id: member.map(str::to_string),
        roles: [role.to_string()].into_iter().collect(),
        primary_role: Some(role.to_string()),
        trusted_verifier: role.contains("verifier"),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl ReadService for StubService {
    fn runtime(&self) -> Result<RuntimeInfo, DomainError> {
        self.runtime_result.clone()
    }

    async fn authorize(
        &self,
        credentials: Credentials<'_>,
        route: ReadRoute,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        let auth = match credentials {
            Credentials::Bearer("member") => context(Some("Ada"), "prover"),
            Credentials::Bearer("prover-instance") => AuthContext {
                instance_enabled: Some(true),
                ..context(Some("Ada"), "prover")
            },
            Credentials::Bearer("verifier") => context(Some("Vera"), "draft_verifier"),
            Credentials::Bearer("planner") => context(None, "planner"),
            Credentials::Bearer("named-planner") => context(Some("PlanA"), "planner"),
            Credentials::Bearer("admin") => context(Some("Ops"), "admin"),
            Credentials::Bearer(raw) if raw == session_cookie_for("member") => {
                context(Some("Ada"), "prover")
            }
            Credentials::Bearer(raw) if raw == session_cookie_for("planner") => {
                context(None, "planner")
            }
            Credentials::Bearer(raw) if raw == session_cookie_for("admin") => {
                context(Some("Ops"), "admin")
            }
            _ => AuthContext::default(),
        };
        let is_public = matches!(&self.runtime_result, Ok(info) if info.public_dashboard);
        if !auth.authenticated() && route == ReadRoute::Runtime && !is_public {
            return Err(DomainError::Unauthorized("bearer token required".into()));
        }
        auth.authorize(route)?;
        Ok(auth)
    }

    async fn health(&self, auth: &AuthContext) -> Result<Value, DomainError> {
        Ok(json!({
            "ok": true,
            "version": HOST_VERSION,
            "backend": "lean",
            "api_mode": "headless",
            "database_backend": "postgresql",
            "verifier_mode": "remote",
            "role": auth.primary_role,
            "member_id": auth.member_id,
        }))
    }

    fn model_tiers(
        &self,
        _auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({
            "sources": ["fixture"],
            "tiers": {"t1": {"rank": 1, "label": "T1", "models": []}},
            "difficulty_target_rank": {},
            "model_id": model_id,
        }))
    }

    async fn cluster_live(
        &self,
        _auth: &AuthContext,
        _now: f64,
        public: bool,
        _host_started_at: Option<f64>,
        _online_window_seconds: f64,
        _sections: pm_service::live::LiveSections,
    ) -> Result<LiveResponse, DomainError> {
        if let Some(error) = &self.live_error {
            return Err(error.clone());
        }
        let payload = json!({
            "runtime": {"service": SERVICE_NAME},
            "online": {"total_nodes": 0, "window_seconds": 300},
            "outcomes": {"tasks_total": 0},
            "tasks_summary": [{
                "task_id": "T-1", "module_name": "Main", "status": "OPEN", "open_nodes": 1
            }],
            "model_tiers_summary": {"t1": 1},
            "recent_activity": {"recent_notes": []},
            "public": public,
        });
        Ok(LiveSnapshot {
            etag: weak_etag(b"live-fixture"),
            payload,
        }
        .into())
    }

    async fn leaderboard(
        &self,
        _now: f64,
        _online_window_seconds: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({"tasks_total": 0, "members": []}))
    }

    async fn cluster_verifiers(
        &self,
        _auth: &AuthContext,
        _now: f64,
    ) -> Result<LiveResponse, DomainError> {
        Ok(LiveSnapshot {
            etag: weak_etag(b"verifiers-fixture"),
            payload: json!({
                "verifier_mode": "remote",
                "backend": "lean",
                "jobs": {"QUEUED": 0, "CLAIMED": 0, "DONE": 1},
                "workers": [],
            }),
        }
        .into())
    }

    async fn site_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        after_id: Option<&str>,
        unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        match unread.unwrap_or("0") {
            "1" | "0" => Ok(json!({"notices": [], "next_cursor": 0, "after_id": after_id})),
            _ => Err(DomainError::BadRequest("unread must be 0 or 1".into())),
        }
    }

    async fn agent_notices(
        &self,
        _auth: &AuthContext,
        _now: f64,
        _after_id: Option<&str>,
        _unread: Option<&str>,
    ) -> Result<Value, DomainError> {
        Ok(json!({"notices": [], "next_cursor": 0}))
    }

    async fn worker_broadcasts(
        &self,
        _recipient: Option<&str>,
        _now: f64,
    ) -> Result<Option<Value>, DomainError> {
        Ok(None)
    }

    async fn list_tasks(
        &self,
        _auth: &AuthContext,
        _now: f64,
        query: TaskQuery,
    ) -> Result<Vec<Value>, DomainError> {
        Ok(vec![json!({
            "task_id": "T-1",
            "module_name": "Main",
            "status": "OPEN",
            "open_nodes": 1,
            "ready_only": query.ready_only,
        })])
    }

    async fn task_overview(
        &self,
        auth: &AuthContext,
        _now: f64,
        task_id: &str,
    ) -> Result<Value, DomainError> {
        if task_id != "T-proof" {
            let mut payload = json!({"task_id": task_id, "nodes": [], "pruned_nodes_count": 0});
            if auth.planner() || auth.roles.contains("prover") {
                payload["pending_proposals"] = json!([{"proposal_id":"rp-1"}]);
            }
            return Ok(payload);
        }
        let mut payload = json!({
            "task_id": task_id,
            "pending_proposals": [{"proposal_id":"rp-1"}],
            "pruned_nodes_count": 1,
            "nodes": [
                {"node_id":"live","status":"OPEN"},
                {"node_id":"pruned","status":"PRUNED"}
            ]
        });
        if auth.planner() || auth.roles.contains("prover") {
            payload["pending_proposals"] = json!([{"proposal_id":"rp-1"}]);
        }
        if auth.planner() {
            payload["merged_source"] = json!("theorem full : True := by trivial");
        }
        Ok(payload)
    }

    async fn task_notes(
        &self,
        _auth: &AuthContext,
        _now: f64,
        task_id: &str,
        _query: &pm_domain::TaskNoteQuery,
    ) -> Result<Value, DomainError> {
        Ok(json!({"task_id": task_id, "notes": []}))
    }

    async fn dispatch_queue(
        &self,
        _auth: &AuthContext,
        _now: f64,
        query: &pm_service::dispatch::DispatchQuery,
    ) -> Result<Value, DomainError> {
        Ok(json!({"backend": "lean", "queue": [], "tags": query.required_tags}))
    }
}
