use super::*;

impl MemRepo {
    pub(super) fn claim_resend(
        &self,
        job: &ExternalVerificationJobRecord,
        now: f64,
        cutoff: f64,
    ) -> Result<bool, DataError> {
        let mut state = self.0.lock().unwrap();
        let current = &state.jobs[&job.job_id];
        if !current.pending || !current.verifier_request_id.starts_with("pending-") {
            return Ok(false);
        }
        let last = state
            .replan_resends
            .entry(job.job_id.clone())
            .or_insert(job.created_at);
        if *last >= cutoff {
            return Ok(false);
        }
        *last = now;
        Ok(true)
    }

    pub(super) fn expire_missing_job(
        &self,
        job: &ExternalVerificationJobRecord,
        cutoff: f64,
        result_json: &str,
        now: f64,
    ) -> Result<Option<ExternalVerificationJobRecord>, DataError> {
        let mut state = self.0.lock().unwrap();
        let last = state
            .replan_resends
            .get(&job.job_id)
            .copied()
            .unwrap_or(job.created_at);
        let current = state.jobs.get_mut(&job.job_id).unwrap();
        if current.pending
            && current.verifier_request_id.starts_with("pending-")
            && current.verifier_request_json == job.verifier_request_json
            && last < cutoff
        {
            current.status = "DONE".into();
            current.pending = false;
            current.result_json = Some(result_json.into());
            current.updated_at = now;
        }
        Ok(Some(current.clone()))
    }
}
