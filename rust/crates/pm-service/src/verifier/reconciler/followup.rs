//! A bounded, read-only probe of retired executions, separate from delivery
//! of already verified draft terminal events. No path here can enqueue work.
use super::*;
use pm_data::ExternalVerifierFollowup;

/// Both PMV and PMEV reject not_run for a draft. Legacy PMV also emits
/// invalid_input for a non-retryable worker-side infrastructure problem.
pub(super) fn valid_draft_status(status: &TrustedJobStatus) -> bool {
    match status {
        TrustedJobStatus::DraftCompleted {
            outcome,
            failure_class,
            worker_id,
            ..
        } => {
            worker_id.is_some()
                && matches!(
                    (outcome.as_str(), failure_class.as_deref()),
                    ("passed", None)
                        | ("failed", Some("proof_rejected"))
                        | (
                            "infra_fault",
                            Some("resource_limit" | "timeout" | "environment" | "invalid_input")
                        )
                )
        }
        TrustedJobStatus::Pending { state } => matches!(state.as_str(), "queued" | "leased"),
        TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. } => true,
        // DAG drafts use the formal channel's signed transport. This is never
        // permission to commit a draft as a proof.
        TrustedJobStatus::Completed { .. } => true,
    }
}

fn observation(operation: &str, status: TrustedJobStatus) -> Option<(&'static str, String)> {
    if operation == "verify_draft" && !valid_draft_status(&status) {
        return None;
    }
    let (outcome, summary) = match status {
        TrustedJobStatus::DraftCompleted {
            outcome,
            failure_class,
            detail,
            worker_id,
            peak_rss_mb,
        } if operation == "verify_draft" => {
            let summary = json!([outcome, failure_class, detail, worker_id, peak_rss_mb]);
            (outcome, summary)
        }
        TrustedJobStatus::Completed {
            outcome,
            trusted,
            verified,
            receipt_json,
            ..
        } if operation == "verify_draft"
            || (operation == "submit_proof"
                && match outcome.as_str() {
                    "passed" => trusted && verified,
                    "failed" => trusted,
                    "infra_fault" | "not_run" => true,
                    _ => false,
                }) =>
        {
            (outcome, receipt_json)
        }
        TrustedJobStatus::Exhausted | TrustedJobStatus::ExhaustedWithDetails { .. } => {
            ("exhausted".to_owned(), json!("exhausted"))
        }
        _ => return None,
    };
    let status = match outcome.as_str() {
        "passed" => "passed",
        "failed" => "failed",
        "infra_fault" | "not_run" | "exhausted" => "error",
        _ => return None,
    };
    Some((
        status,
        hex::encode(Sha256::digest(summary.to_string().as_bytes())),
    ))
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    async fn followup(&self, item: &ExternalVerifierFollowup, now: f64) -> Result<(), DomainError> {
        let request: VerifierRequestEnvelope = serde_json::from_str(&item.request_json)
            .map_err(|_| DomainError::Internal("invalid stored request".into()))?;
        if request.delivery_id != item.job_id {
            return Err(DomainError::Internal("follow-up job mismatch".into()));
        }
        if let Some(status) = &item.status {
            if item.operation != "verify_draft" {
                return Err(DomainError::Internal(
                    "unexpected non-draft notification".into(),
                ));
            }
            self.api
                .record_router_terminal(&request, status, item.late, item.refunded)
                .await?;
            return self
                .repo
                .acknowledge_verifier_notification(item, now)
                .await
                .map_err(DataError::into_domain);
        }
        let pilot = request
            .request_id
            .starts_with(crate::verifier::client::formal::PREFIX);
        let observed = if pilot
            && self
                .repo
                .formal_job_retired(&item.job_id)
                .await
                .map_err(DataError::into_domain)?
        {
            Some(("error", hex::encode(Sha256::digest(b"formal-retired"))))
        } else {
            match self.api.probe_trusted_status(&request).await {
                Err(err)
                    if !item.acknowledged && crate::verifier::client::is_confirmed_unsent(&err) =>
                {
                    Some(("unsent", hex::encode(Sha256::digest(b"confirmed-unsent"))))
                }
                Err(err) => return Err(err),
                Ok(status) => {
                    if pilot {
                        let TrustedJobStatus::Completed { receipt_json, .. } = &status else {
                            return Ok(());
                        };
                        self.repo
                            .verify_late_formal_receipt(&item.job_id, receipt_json)
                            .await
                            .map_err(DataError::into_domain)?;
                    }
                    observation(&item.operation, status)
                }
            }
        };
        if let Some((status, digest)) = observed {
            self.repo
                .record_late_verifier_status(&item.job_id, &item.request_json, status, &digest, now)
                .await
                .map_err(DataError::into_domain)?;
        }
        Ok(())
    }

    pub(super) async fn sweep_followups(
        &self,
        notifications: bool,
        now: f64,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        if should_stop() {
            return;
        }
        let Ok(items) = self.repo.claim_verifier_followups(notifications, now).await else {
            tracing::warn!(
                notifications,
                "failed to claim external verifier follow-ups"
            );
            return;
        };
        let process = async |item: Option<&ExternalVerifierFollowup>| {
            let Some(item) = item else { return };
            match tokio::time::timeout(Duration::from_secs(2), self.followup(item, now)).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::warn!(job_id = %item.job_id, error = %err, "verifier follow-up deferred")
                }
                Err(_) => tracing::warn!(job_id = %item.job_id, "verifier follow-up timed out"),
            }
        };
        for batch in items.chunks(4) {
            if should_stop() {
                break;
            }
            tokio::join!(
                process(batch.first()),
                process(batch.get(1)),
                process(batch.get(2)),
                process(batch.get(3))
            );
        }
    }
}
