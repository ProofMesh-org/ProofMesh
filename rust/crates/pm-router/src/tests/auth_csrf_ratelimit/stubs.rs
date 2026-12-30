pub(super) struct CsrfWebFlow(pub(super) &'static str);

#[async_trait::async_trait]
impl pm_service::account::web::WebFlow for CsrfWebFlow {
    fn origin(&self) -> &str {
        self.0
    }
    async fn start(&self, _: &str, _: f64) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn finish(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<(String, String), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn session(&self, _: &str, _: f64) -> Result<Option<(String, bool)>, DomainError> {
        Ok(None)
    }
    async fn logout(&self, _: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

struct AcceptingMcp;

#[async_trait::async_trait]
impl McpControlService for AcceptingMcp {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        match credentials {
            Credentials::Bearer("member") => Ok(pm_service::mcp::McpSession::from_auth(context(
                Some("Ada"),
                "prover",
            ))),
            Credentials::Bearer(raw) if raw == session_cookie_for("member") => Ok(
                pm_service::mcp::McpSession::from_auth(context(Some("Ada"), "prover")),
            ),
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }

    async fn authenticate_verification_job(
        &self,
        credentials: Credentials<'_>,
        now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        self.authenticate_mcp(credentials, now).await
    }

    async fn dispatch_mcp(
        &self,
        _session: &pm_service::mcp::McpSession,
        message: &Value,
        _now: f64,
    ) -> pm_service::mcp::McpOutcome {
        pm_service::mcp::McpOutcome::Reply(json!({
            "jsonrpc": "2.0",
            "id": message["id"],
            "result": {"ok": true},
        }))
    }

    async fn enqueue_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Ok(json!({
            "job_id": "vj_0123456789abcdef0123456789abcdef",
            "status": "QUEUED",
        }))
    }

    async fn get_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _job_id: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::NotFound("not found".into()))
    }
}

struct AcceptingPolicyPlanner;

#[async_trait::async_trait]
impl PlannerControlService for AcceptingPolicyPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }
    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        match credentials {
            Credentials::Bearer("named-planner") => Ok(context(Some("PlanA"), "planner")),
            Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
            Credentials::Bearer(raw) if raw == session_cookie_for("admin") => {
                Ok(context(Some("Ops"), "admin"))
            }
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }
    async fn task_credits(&self, _: &str) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn create_task(
        &self,
        _: &pm_domain::PlannerActor,
        _: pm_domain::CreateTaskInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn update_task_policy(
        &self,
        actor: &pm_domain::PlannerActor,
        input: pm_domain::UpdateTaskPolicyInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        pm_domain::check_can_manage_task(actor, Some("owner"), &[], input.co_planners.is_some())?;
        if input
            .expected_co_planners
            .is_some_and(|ids| !ids.is_empty())
        {
            return Err(DomainError::Conflict(
                "task co_planners changed during policy update".into(),
            ));
        }
        Ok(pm_domain::TaskPolicyMetadata {
            task_id: input.task_id,
            module_name: "Demo.Task".into(),
            status: "ACTIVE".into(),
            backend: "lean".into(),
            owner_planner: None,
            co_planners: input.co_planners.unwrap_or_default(),
            priority: input.priority.unwrap_or(10),
            tags: input.tags.unwrap_or_default(),
            dispatch_enabled: input.dispatch_enabled.unwrap_or(true),
            pause_reason: None,
        })
    }
    async fn verify_node_in_task(&self, _: &str, _: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn set_node_guidance(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn set_node_routing(
        &self,
        _: &pm_domain::PlannerActor,
        _: pm_domain::SetNodeRoutingInput,
    ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn force_release_node(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: Option<i32>,
        _: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn review_count_counterexample(
        &self,
        _: &pm_domain::PlannerActor,
        _: &pm_domain::ReviewCountCounterexampleRequest,
    ) -> Result<pm_domain::ReviewCountCounterexampleResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn list_replan_proposals(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        Ok(Vec::new())
    }
    async fn approve_replan_proposal(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: &str,
        _: &str,
        _: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
    async fn reject_replan_proposal(
        &self,
        _: &pm_domain::PlannerActor,
        _: &str,
        _: pm_domain::RejectReplanProposalInput,
        _: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}
