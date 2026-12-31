pub(super) struct FailingApi {
    pub(super) enqueue_err: DomainError,
    pub(super) poll_res: Result<TrustedJobStatus, DomainError>,
}

#[async_trait]
impl ExternalVerifierApi for FailingApi {
    fn trusted_scope(&self) -> Option<(&str, &str)> {
        Some(("lean4:l1", "lean436"))
    }
    async fn enqueue_trusted_lean(&self, _: &VerifierLeanPayload) -> Result<String, DomainError> {
        Err(self.enqueue_err.clone())
    }
    async fn enqueue_trusted_request(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<String, DomainError> {
        Err(self.enqueue_err.clone())
    }
    async fn poll_trusted_status(
        &self,
        _: &VerifierRequestEnvelope,
    ) -> Result<TrustedJobStatus, DomainError> {
        self.poll_res.clone()
    }
}

fn leaf_fixture() -> LeafVerificationContext {
    LeafVerificationContext {
        node_id: "n-1".into(),
        task_id: "t-1".into(),
        node_version: 1,
        lease_epoch: 2,
        status: "LEASED".into(),
        claimed_by: Some("Ada:1".into()),
        lease_expires_at: Some(500.0),
        model_id: "unknown".into(),
        max_verify_attempts: None,
        verify_attempts_used: 0,
        session_deadline_at: None,
        statement: "2 + 2 = 4".into(),
        node_imports: vec!["Mathlib".into()],
        task_imports: vec!["Mathlib".into()],
        allowed_imports: vec!["Mathlib".into()],
        shared_prelude: String::new(),
        module_name: "Demo".into(),
        backend: "lean".into(),
        deps: vec![],
    }
}

fn proof_input(sub: &str) -> McpProofDispatchInput {
    McpProofDispatchInput {
        operation: "submit_proof".into(),
        node_id: "n-1".into(),
        proof_body: "by decide".into(),
        helpers: String::new(),
        imports: Some(vec!["Mathlib".into()]),
        verifier_channel: pm_domain::VerifierChannel::Default,
        modules: None,
        agent_id: "Ada:1".into(),
        member_id: "Ada".into(),
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        lease_epoch: Some(2),
        submission_id: Some(sub.into()),
        explicit_submission: true,
        request_digest: "a".repeat(64),
        payload_json:
            json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[1,2,3]})
                .to_string(),
        lease_ttl_seconds: 1800.0,
        now: 100.0,
    }
}

fn decomp_input(sub: &str) -> McpDecompositionDispatchInput {
    McpDecompositionDispatchInput {
        commit_req: CommitDecompositionRequest {
            operation: "submit_skeleton".into(),
            parent_node_id: "n-1".into(),
            agent_id: "Ada:1".into(),
            member_key: "Ada".into(),
            lease_epoch: Some(2),
            expected_version: None,
            glue_proof:
                "by\n  have h1 : 4 = 2 + 2 := by exact micro_0123456789abcdef_1\n  exact h1.symm"
                    .into(),
            glue_helpers: String::new(),
            parent_imports: vec![],
            children: vec![ChildNodeSpec {
                node_id: "micro_0123456789abcdef_1".into(),
                hole_name: Some("h1".into()),
                statement: "4 = 2 + 2".into(),
                imports: vec![],
                depends_on: vec![],
                difficulty: "chore".into(),
                ..Default::default()
            }],
            shared_child_ids: vec![],
            keep_child_id: None,
            keep_fallback: "rollback".into(),
            allowed_tiers: vec![],
            max_active_leases_per_member: Some(4),
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            submission_id: Some(sub.into()),
            request_digest: Some("b".repeat(64)),
            now: 100.0,
        },
        submitted_imports: None,
        authenticated_member: Some("Ada".into()),
        instance_session: None,
        primary_role: Some("prover".into()),
        explicit_submission: true,
        request_digest: "b".repeat(64),
        auth: crate::auth::AuthContext::default(),
        model_tiers: crate::live::ModelTierCatalog::default(),
    }
}
