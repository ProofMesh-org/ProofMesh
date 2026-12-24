use super::{random_job_id, ExternalVerifierBridge};
use crate::verifier::{is_lean_l1_capability, VerifierRequestEnvelope};
use pm_data::{repo::PgRepositories, ExternalVerifierRepository};
use pm_domain::{CreateExternalVerificationJobRequest, DomainError, ExternalVerificationJobRecord};
use serde_json::{json, Value};

impl ExternalVerifierBridge<PgRepositories> {
    /// Rebuild and optionally re-dispatch a previously accepted leaf proof.
    pub(crate) async fn recover_one(
        &self,
        source: &ExternalVerificationJobRecord,
        operator: &str,
        execute: bool,
        now: f64,
    ) -> Result<(&'static str, Option<String>), DomainError> {
        if !source.job_id.starts_with("vj_")
            || source.job_id.len() != 35
            || source.request_digest.len() != 64
        {
            return Err(DomainError::Conflict("invalid_source".into()));
        }

        let mut payload: Value = serde_json::from_str(&source.payload_json)
            .map_err(|_| DomainError::Conflict("invalid_stored_input".into()))?;
        let Some(fields) = payload.as_object_mut() else {
            return Err(DomainError::Conflict("invalid_stored_input".into()));
        };
        fields.remove("recovery");
        let stored_digest_matches =
            crate::mcp::submission_payload_digest(&payload) == source.request_digest;
        let mut without_imports = payload.clone();
        without_imports
            .as_object_mut()
            .expect("object checked")
            .remove("imports");
        let imports_were_omitted = !stored_digest_matches
            && crate::mcp::submission_payload_digest(&without_imports) == source.request_digest;
        if !stored_digest_matches && !imports_were_omitted {
            return Err(DomainError::Conflict("input_digest_mismatch".into()));
        }

        let proof_body = payload
            .get("proof_body")
            .and_then(Value::as_str)
            .ok_or_else(|| DomainError::Conflict("proof_missing".into()))?;
        let helpers = payload
            .get("helpers")
            .and_then(Value::as_str)
            .ok_or_else(|| DomainError::Conflict("helpers_missing".into()))?;
        let imports: Vec<String> = serde_json::from_value(payload["imports"].clone())
            .map_err(|_| DomainError::Conflict("invalid_stored_imports".into()))?;
        let token_counts = payload
            .get("tokens")
            .and_then(Value::as_array)
            .filter(|tokens| tokens.len() == 3)
            .ok_or_else(|| DomainError::Conflict("invalid_token_counts".into()))?;
        let read_count = |index: usize| {
            token_counts[index]
                .as_i64()
                .ok_or_else(|| DomainError::Conflict("invalid_token_counts".into()))
        };
        crate::mcp::validate_token_usage(
            Some(read_count(2)?),
            Some(read_count(0)?),
            Some(read_count(1)?),
        )
        .map_err(|_| DomainError::Conflict("invalid_token_counts".into()))?;

        let ctx = self
            .repo
            .load_leaf_verification_context(&source.node_id)
            .await
            .map_err(pm_data::DataError::into_domain)?
            .ok_or_else(|| DomainError::Conflict("target_missing".into()))?;
        if ctx.backend != "lean"
            || ctx.node_id != source.node_id
            || ctx.task_id != source.task_id
            || ctx.node_version != source.node_version
            || ctx.status != "OPEN"
        {
            return Err(DomainError::Conflict("target_changed".into()));
        }
        let assembled = super::super::assembly::assemble_leaf_obligation(
            &ctx,
            proof_body,
            helpers,
            if imports_were_omitted {
                None
            } else {
                Some(&imports)
            },
        )
        .map_err(|_| DomainError::Conflict("proof_input_invalid".into()))?;
        if imports_were_omitted && !assembled.effective_imports.iter().eq(imports.iter()) {
            return Err(DomainError::Conflict("default_imports_changed".into()));
        }

        let original: VerifierRequestEnvelope = serde_json::from_str(&source.verifier_request_json)
            .map_err(|_| DomainError::Conflict("invalid_source_request".into()))?;
        let Some((trusted_cap, trusted_env)) = self.api.trusted_scope() else {
            return Err(DomainError::ServiceUnavailable(
                "trusted_verifier_unavailable".into(),
            ));
        };
        if !is_lean_l1_capability(trusted_cap) {
            return Err(DomainError::ServiceUnavailable(
                "unsupported_trusted_capability".into(),
            ));
        }
        // Replay the same builder used by live MCP submissions. Only the job
        // and request IDs change. A crash before attach can leave pending-*
        // on a settled row, but the stored envelope must always match exactly.
        let mut lean_payload = super::leaf_payload(
            &ctx,
            assembled,
            &source.job_id,
            &source.member_id,
            false,
            trusted_cap,
            trusted_env,
        );
        if original != lean_payload.request
            || (source.verifier_request_id != original.request_id
                && source.verifier_request_id != format!("pending-{}", &source.job_id[3..]))
        {
            return Err(DomainError::Conflict("source_request_mismatch".into()));
        }
        let job_id = random_job_id()?;
        lean_payload.request.delivery_id = job_id.clone();
        lean_payload.request.request_id = format!("pmjob-{}", &job_id[3..]);
        let req_json = serde_json::to_string(&lean_payload.request)
            .map_err(|_| DomainError::Internal("request_serialize_failed".into()))?;
        let next_epoch = ctx
            .lease_epoch
            .checked_add(1)
            .ok_or_else(|| DomainError::Conflict("lease_epoch_exhausted".into()))?;
        let recovery_req = CreateExternalVerificationJobRequest {
            job_id: job_id.clone(),
            operation: source.operation.clone(),
            node_id: source.node_id.clone(),
            task_id: source.task_id.clone(),
            node_version: ctx.node_version,
            lease_epoch: next_epoch,
            agent_id: source.agent_id.clone(),
            member_id: source.member_id.clone(),
            authenticated_member: source.authenticated_member.clone(),
            instance_session: source.instance_session.clone(),
            submission_id: job_id.clone(),
            explicit_submission: true,
            request_digest: source.request_digest.clone(),
            payload_json: source.payload_json.clone(),
            verifier_target: "trusted".into(),
            verifier_request_id: format!("pending-{}", &job_id[3..]),
            verifier_request_json: req_json,
            lease_ttl_seconds: 600.0,
            now,
        };
        self.repo
            .reserve_recovery_job(source, &ctx, &recovery_req, operator, execute)
            .await
            .map_err(pm_data::DataError::into_domain)?;
        if !execute {
            return Ok(("eligible", None));
        }

        let (status, saved) = if self.api.enqueue_trusted_lean(&lean_payload).await.is_err() {
            let result = json!({
                "ok": false,
                "verified": false,
                "trusted": false,
                "draft_only": false,
                "compiler_checked": false,
                "execution_class": "ENV_FAULT",
                "retryable": true,
                "outcome": "infra_fault",
                "failure_class": "environment",
                "recovery_dispatch_failed": true,
                "error": "recovery_dispatch_failed",
            })
            .to_string();
            (
                "dispatch_failed",
                self.repo.complete_external_job(&job_id, &result, now).await,
            )
        } else {
            (
                "submitted",
                self.repo
                    .attach_external_job_request(
                        &job_id,
                        &lean_payload.request.request_id,
                        &recovery_req.verifier_request_json,
                        now,
                    )
                    .await,
            )
        };
        // Reservation is durable even if acknowledgement persistence fails.
        // Preserve the job ID so operators can follow the normal sweeper.
        let status = if matches!(saved, Ok(Some(_))) {
            status
        } else {
            "pending_reconciliation"
        };
        Ok((status, Some(job_id)))
    }
}
