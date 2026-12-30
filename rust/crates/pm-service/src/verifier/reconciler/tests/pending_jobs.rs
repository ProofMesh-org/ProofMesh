use super::*;

#[tokio::test]
async fn corrupt_payload_json_completes_as_terminal_non_retryable_fault() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());

    let jobs = [
        sample_pending_job(
            "vj_00000000000000000000000000000001",
            "submit_proof",
            "pmjob-proof-corrupt",
            "{not valid json",
            100.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000002",
            "submit_refinement",
            "pmjob-ref-corrupt",
            "{}",
            101.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000003",
            "submit_skeleton",
            "pmjob-skel-corrupt",
            "not-json-at-all",
            102.0,
        ),
        sample_pending_job(
            "vj_00000000000000000000000000000004",
            "submit_skeleton",
            "pminline-corrupt-pass",
            "{corrupt inline plan",
            103.0,
        ),
    ];
    {
        let mut state = repo.0.lock().unwrap();
        for job in &jobs {
            state.jobs.insert(job.job_id.clone(), job.clone());
        }
    }

    let api = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api.clone());

    let settled = bridge.reconcile_pending_mcp_jobs(110.0).await;
    assert_eq!(settled, 4);
    assert!(repo
        .list_pending_external_jobs(64)
        .await
        .unwrap()
        .is_empty());

    // Also cover `settle_inline_plan` entered via `TrustedJobStatus::Exhausted`.
    let exhausted_inline = sample_pending_job(
        "vj_00000000000000000000000000000005",
        "submit_refinement",
        "pminline-corrupt-exhausted",
        "{\"unexpected\":true}",
        104.0,
    );
    repo.0
        .lock()
        .unwrap()
        .jobs
        .insert(exhausted_inline.job_id.clone(), exhausted_inline.clone());
    *api.trusted_status.lock().unwrap() = Ok(TrustedJobStatus::Exhausted);
    assert_eq!(bridge.reconcile_pending_mcp_jobs(112.0).await, 1);
    assert!(repo
        .list_pending_external_jobs(64)
        .await
        .unwrap()
        .is_empty());

    let state = repo.0.lock().unwrap();
    assert!(state.committed_nodes.is_empty());
    assert!(state.committed_decomps.is_empty());
    for job_id in jobs
        .iter()
        .map(|j| j.job_id.as_str())
        .chain(std::iter::once(exhausted_inline.job_id.as_str()))
    {
        let stored = state.jobs.get(job_id).unwrap();
        assert!(!stored.pending, "job {job_id} must leave pending queue");
        assert_eq!(stored.status, "DONE");
        let result: Value = serde_json::from_str(stored.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["execution_class"], "CORRUPT_PAYLOAD");
        assert_eq!(result["error_code"], "CORRUPT_PAYLOAD");
        assert_eq!(result["retryable"], false);
    }
}

#[tokio::test]
async fn reconcile_pending_mcp_jobs_rotates_failing_jobs_to_prevent_head_of_line_starvation() {
    let repo = MemRepo::default();
    repo.0.lock().unwrap().leaf = Some(sample_leaf());

    let valid_payload =
        json!({"proof_body":"by decide","helpers":"","imports":["Mathlib"],"tokens":[1,2,3]})
            .to_string();
    {
        let mut state = repo.0.lock().unwrap();
        // Fill the entire LIMIT 64 window with older failing jobs (`updated_at = 100.0`).
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            state.fail_commit_job_ids.insert(job_id.clone());
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-fail-{idx}"),
                    &valid_payload,
                    100.0,
                ),
            );
        }
        // Place two healthy jobs behind the 64 failing jobs (`updated_at = 105.0`).
        for idx in 64..66 {
            let job_id = format!("vj_{idx:032x}");
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-ok-{idx}"),
                    &valid_payload,
                    105.0,
                ),
            );
        }
    }

    let api = FakeApi::new(true, Ok(formal_result(true)));
    let bridge = ExternalVerifierBridge::new(repo.clone(), api);

    // Sweep 1 hits the 64 failing jobs, touches every one past 105.0, and settles 0.
    assert_eq!(bridge.reconcile_pending_mcp_jobs(110.0).await, 0);
    {
        let state = repo.0.lock().unwrap();
        assert_eq!(state.touched_jobs.len(), 64);
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            assert!(
                state.jobs[&job_id].updated_at >= 110.0,
                "failing job {job_id} must rotate past healthy jobs"
            );
        }
    }

    // Sweep 2 picks the two healthy jobs first (updated_at = 105.0 < 110.0) and settles both.
    assert_eq!(bridge.reconcile_pending_mcp_jobs(111.0).await, 2);
    {
        let state = repo.0.lock().unwrap();
        for idx in 64..66 {
            let job_id = format!("vj_{idx:032x}");
            assert!(
                !state.jobs[&job_id].pending,
                "healthy job {job_id} must not be starved"
            );
            assert_eq!(state.jobs[&job_id].status, "DONE");
        }
    }

    // Even when the caller's clock does not advance (`now <= prev_updated_at`),
    // failing jobs still strictly advance `updated_at` so healthy ties are never starved.
    let same_ts_repo = MemRepo::default();
    same_ts_repo.0.lock().unwrap().leaf = Some(sample_leaf());
    {
        let mut state = same_ts_repo.0.lock().unwrap();
        for idx in 0..64 {
            let job_id = format!("vj_{idx:032x}");
            state.fail_commit_job_ids.insert(job_id.clone());
            state.jobs.insert(
                job_id.clone(),
                sample_pending_job(
                    &job_id,
                    "submit_proof",
                    &format!("pmjob-same-{idx}"),
                    &valid_payload,
                    200.0,
                ),
            );
        }
        let healthy_id = format!("vj_{:032x}", 0xff);
        state.jobs.insert(
            healthy_id.clone(),
            sample_pending_job(
                &healthy_id,
                "submit_proof",
                "pmjob-same-ok",
                &valid_payload,
                200.0,
            ),
        );
    }
    let same_ts_bridge = ExternalVerifierBridge::new(
        same_ts_repo.clone(),
        FakeApi::new(true, Ok(formal_result(true))),
    );
    assert_eq!(same_ts_bridge.reconcile_pending_mcp_jobs(200.0).await, 0);
    assert_eq!(same_ts_bridge.reconcile_pending_mcp_jobs(200.0).await, 1);
    assert!(!same_ts_repo.0.lock().unwrap().jobs[&format!("vj_{:032x}", 0xff)].pending);
}
