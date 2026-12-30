use super::*;

impl MemRepo {
    pub(super) fn skip_superseded_deliveries(
        &self,
        capability: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<u64, DataError> {
        let mut state = self.0.lock().unwrap();
        let mut skipped = 0u64;
        let mut to_record = Vec::new();
        for d in &mut state.deliveries {
            if d.capability == capability
                && project_id.is_none_or(|p| p == d.project_id)
                && build_tier.is_none_or(|tier| d.work_spec["build_tier"] == tier)
                && d.dispatch_state == "pending_dispatch"
                && (d.review_status == "needs_revision" || d.work_version != d.current_work_version)
            {
                d.dispatch_state = "skipped".into();
                skipped += 1;
                to_record.push((d.project_id.clone(), d.delivery_id.clone()));
            }
        }
        for key in to_record {
            state
                .delivery_outcomes
                .insert(key, ("skipped".into(), "unverified".into()));
        }
        Ok(skipped)
    }

    pub(super) fn active_deliveries(
        &self,
        capability: &str,
        environment: &str,
        project_id: Option<&str>,
        build_tier: Option<&str>,
    ) -> Result<Vec<DeliveryVerificationCandidate>, DataError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .deliveries
            .iter()
            .filter(|d| {
                d.capability == capability
                    && project_id.is_none_or(|p| p == d.project_id)
                    && ((d.dispatch_state == "dispatched" && d.environment_id == environment)
                        || (d.dispatch_state == "pending_dispatch"
                            && build_tier.is_none_or(|tier| d.work_spec["build_tier"] == tier)
                            && d.bench_enabled
                            && d.work_version == d.current_work_version
                            && matches!(
                                (d.review_status.as_str(), d.work_status.as_str()),
                                ("pending", "SUBMITTED") | ("accepted", "ACCEPTED")
                            )))
            })
            .cloned()
            .collect())
    }

    pub(super) fn touch_delivery(
        &self,
        project_id: &str,
        delivery_id: &str,
    ) -> Result<(), DataError> {
        self.0
            .lock()
            .unwrap()
            .touched_deliveries
            .push((project_id.to_owned(), delivery_id.to_owned()));
        Ok(())
    }

    pub(super) fn mark_dispatched(
        &self,
        project_id: &str,
        delivery_id: &str,
        environment_id: &str,
        request_id: &str,
        request_json: &str,
        verifier_content_sha256: &str,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.environment_id = environment_id.to_owned();
            d.verifier_request_id = request_id.to_owned();
            d.verifier_request_json = Some(request_json.to_owned());
            d.verifier_content_sha256 = Some(verifier_content_sha256.to_owned());
            d.dispatch_state = "dispatched".into();
        }
        Ok(())
    }

    pub(super) fn record_delivery_outcome(
        &self,
        project_id: &str,
        delivery_id: &str,
        dispatch_state: &str,
        verification_status: &str,
    ) -> Result<(), DataError> {
        let mut state = self.0.lock().unwrap();
        if let Some(d) = state
            .deliveries
            .iter_mut()
            .find(|d| d.project_id == project_id && d.delivery_id == delivery_id)
        {
            d.dispatch_state = dispatch_state.to_owned();
        }
        state.delivery_outcomes.insert(
            (project_id.to_owned(), delivery_id.to_owned()),
            (dispatch_state.to_owned(), verification_status.to_owned()),
        );
        Ok(())
    }
}
