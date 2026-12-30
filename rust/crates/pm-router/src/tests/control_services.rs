struct StubMetrics;

#[async_trait::async_trait]
impl MetricsService for StubMetrics {
    async fn render_metrics(&self, _now: f64) -> Result<String, DomainError> {
        Ok("# TYPE proofmesh_verification_jobs gauge\nproofmesh_verification_jobs 0\n".to_string())
    }
}

struct StubMcp;

#[async_trait::async_trait]
impl McpControlService for StubMcp {
    async fn authenticate_mcp(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<pm_service::mcp::McpSession, DomainError> {
        match credentials {
            Credentials::Bearer("member") => {
                let auth = context(Some("Ada"), "prover");
                Ok(pm_service::mcp::McpSession::from_auth(auth))
            }
            Credentials::Bearer("verifier") => Err(DomainError::Forbidden(
                "verifier role restricted to worker endpoints".into(),
            )),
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
        if message.get("id").is_none() {
            return pm_service::mcp::McpOutcome::NotificationAccepted;
        }
        pm_service::mcp::McpOutcome::Reply(json!({
            "jsonrpc": "2.0",
            "id": message["id"],
            "result": {"ok": true, "native": true},
        }))
    }

    async fn enqueue_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _args: &Value,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn get_verification_job(
        &self,
        _session: &pm_service::mcp::McpSession,
        _job_id: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}

struct StubPlanner;

#[async_trait::async_trait]
impl PlannerControlService for StubPlanner {
    fn default_backend(&self) -> &str {
        "lean"
    }

    async fn authenticate(
        &self,
        credentials: Credentials<'_>,
        _now: f64,
    ) -> Result<AuthContext, DomainError> {
        match credentials {
            Credentials::Bearer("member") => Ok(context(Some("Ada"), "prover")),
            Credentials::Bearer("planner") => Ok(context(None, "planner")),
            Credentials::Bearer("named-planner") => Ok(context(Some("PlanA"), "planner")),
            Credentials::Bearer("admin") => Ok(context(Some("Ops"), "admin")),
            _ => Err(DomainError::Unauthorized("bearer token required".into())),
        }
    }

    async fn task_credits(&self, _task_id: &str) -> Result<Value, DomainError> {
        Ok(json!({
            "primary_model": "unknown",
            "primary_harness": "unknown",
            "contributors": [],
            "attribution_markdown": "",
        }))
    }

    async fn create_task(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::CreateTaskInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn update_task_policy(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::UpdateTaskPolicyInput,
    ) -> Result<pm_domain::TaskPolicyMetadata, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn verify_node_in_task(&self, _task_id: &str, _node_id: &str) -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn set_node_guidance(
        &self,
        _actor: &pm_domain::PlannerActor,
        _node_id: &str,
        _guidance: &str,
        _expected: Option<&pm_domain::GuidanceBaseline>,
    ) -> Result<pm_domain::SetNodeGuidanceResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn set_node_routing(
        &self,
        _actor: &pm_domain::PlannerActor,
        _input: pm_domain::SetNodeRoutingInput,
    ) -> Result<pm_domain::SetNodeRoutingResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn force_release_node(
        &self,
        _actor: &pm_domain::PlannerActor,
        _node_id: &str,
        _reason: &str,
        _expected_lease_epoch: Option<i32>,
        _now: f64,
    ) -> Result<pm_domain::ForceReleaseNodeResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn review_count_counterexample(
        &self,
        _actor: &pm_domain::PlannerActor,
        req: &pm_domain::ReviewCountCounterexampleRequest,
    ) -> Result<pm_domain::ReviewCountCounterexampleResult, DomainError> {
        if req.failure_id <= 0 {
            return Err(DomainError::BadRequest(
                "failure_id must be a positive integer".into(),
            ));
        }
        Ok(pm_domain::ReviewCountCounterexampleResult {
            node_id: req.node_id.clone(),
            version: 1,
            failure_id: req.failure_id,
            disposition: if req.confirm {
                "CONFIRMED"
            } else {
                "DISMISSED"
            }
            .into(),
            status: if req.confirm { "NEEDS_REPLAN" } else { "OPEN" }.into(),
        })
    }

    async fn list_replan_proposals(
        &self,
        _task_id: &str,
        _status: Option<&str>,
    ) -> Result<Vec<pm_domain::ReplanProposalDetail>, DomainError> {
        Ok(Vec::new())
    }

    async fn approve_replan_proposal(
        &self,
        _actor: &pm_domain::PlannerActor,
        _task_id: &str,
        _proposal_id: &str,
        _review_note: &str,
        _now: f64,
    ) -> Result<Value, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }

    async fn reject_replan_proposal(
        &self,
        _actor: &pm_domain::PlannerActor,
        _task_id: &str,
        _input: pm_domain::RejectReplanProposalInput,
        _now: f64,
    ) -> Result<pm_domain::RejectReplanProposalResult, DomainError> {
        Err(DomainError::ServiceUnavailable("stub".into()))
    }
}
