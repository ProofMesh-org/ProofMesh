use super::*;
use crate::verifier::assembly::assemble_task;
use pm_data::PgRepositories;

impl ExternalVerifierBridge<PgRepositories> {
    /// Poll before enqueueing, so restarts can recover an acknowledged request
    /// without relying on a live client, a proof lease, or a pending MCP job.
    pub async fn reconcile_merge(&self, cursor: &mut String) -> Result<(), DomainError> {
        let Some((capability, environment)) = self.api.trusted_scope() else {
            return Ok(());
        };
        if !is_lean_l1_capability(capability) {
            return Ok(());
        }
        let Some(task) = self
            .repo
            .next_merge_task(cursor)
            .await
            .map_err(DataError::into_domain)?
        else {
            return Ok(());
        };
        cursor.clone_from(&task.task_id);
        let module = match assemble_task(&task) {
            Ok(module) => module,
            Err(error) => {
                self.repo
                    .finish_merge(&task, Err(&error.to_string()))
                    .await
                    .map_err(DataError::into_domain)?;
                return Ok(());
            }
        };
        let root = task
            .nodes
            .iter()
            .find(|n| n.root)
            .expect("validated by assemble_task");
        // Keep the real verifier capability: this is a complete Lean module
        // through the signed Lean transport, never a synthetic Docker L2 run.
        for attempt in 1..=3 {
            let id = format!(
                "merge-{}-{}-{}-{attempt}",
                root.seq,
                task.merge_version,
                &module.content_sha256[..32]
            );
            let request = VerifierRequestEnvelope {
                schema_version: 1,
                request_id: id.clone(),
                project_id: contract_identifier("task", &task.task_id),
                bench_id: "lean4-proof".into(),
                manifest_version: "1".into(),
                work_id: contract_identifier("node", &root.id),
                work_version: task.merge_version as u64,
                delivery_id: id.clone(),
                capability: capability.into(),
                environment_id: environment.into(),
                content_sha256: module.content_sha256.clone(),
            };
            let result = match self.api.poll_trusted_status(&request).await {
                Err(DomainError::NotFound(_)) => {
                    let payload = VerifierLeanPayload {
                        request,
                        source: module.source,
                        signatures: vec![module.signature],
                        allowed_imports: module.allowed_imports,
                        target_module: None,
                    };
                    self.api.enqueue_trusted_lean(&payload).await?;
                    return Ok(());
                }
                Err(err) => return Err(err),
                Ok(TrustedJobStatus::Pending { .. }) => return Ok(()),
                Ok(TrustedJobStatus::Completed {
                    trusted: true,
                    verified: true,
                    ref outcome,
                    failure_class: None,
                    ..
                }) if outcome == "passed" => Ok((module.source.as_str(), id.as_str())),
                Ok(TrustedJobStatus::Completed {
                    trusted: true,
                    ref outcome,
                    failure_class: Some(ref class),
                    ..
                }) if outcome == "failed" && class == "proof_rejected" => {
                    Err("trusted verifier rejected the merged Lean module")
                }
                Ok(_) if attempt < 3 => continue,
                Ok(_) => Err("full-file verification unavailable after three attempts"),
            };
            let applied = self
                .repo
                .finish_merge(&task, result)
                .await
                .map_err(DataError::into_domain)?;
            tracing::info!(task_id=%task.task_id,request_id=%id,applied,passed=result.is_ok(),"whole-task Lean preflight");
            break;
        }
        Ok(())
    }
}
