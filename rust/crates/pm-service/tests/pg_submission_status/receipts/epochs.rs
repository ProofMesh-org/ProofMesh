#[tokio::test]
async fn later_submissions_and_new_epochs_never_overwrite_prior_results() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "m1", "Ada", "Ada", 5).await;
    insert_leased(&pool, "t", "k", "Ada", "Ada", 3).await;
    insert_open(&pool, "t", "sh").await;
    let repo = PgRepositories::new(pool.clone());
    let runtime = Arc::new(RecordingRuntime::new());
    let service = service(&pool, &runtime);
    let ada = prover_session("Ada");

    // Case A: earlier sub-A failed at (node m1, epoch 5); later sub-B on the SAME node
    // and SAME epoch succeeds. Querying sub-A still returns sub-A's failure.
    let a_job = reserve_job(
        &repo,
        40,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-A",
        None,
    )
    .await;
    repo.complete_external_job(
        &a_job, "{}",
        &json!({"ok": false, "execution_class": "PROOF_REJECTED", "retryable": false, "error": "first attempt rejected"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("sub-A failed");
    let b_job = reserve_job(
        &repo,
        41,
        "submit_refinement",
        "t",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        None,
    )
    .await;
    let b_req = decomp_req(
        "submit_refinement",
        "m1",
        "Ada",
        "Ada",
        5,
        "sub-B",
        &["b_child_1", "b_child_2"],
        &["sh"],
        &"4".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&b_req, &b_job, "{}", None, NOW + 30.0)
        .await
        .expect("sub-B succeeds on same node and epoch");

    let view_a = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-A"),
    )
    .await;
    assert_eq!(view_a["status"], "failed", "{view_a}");
    assert_eq!(view_a["job_id"], json!(a_job), "{view_a}");
    assert_eq!(
        view_a["result"]["error"], "first attempt rejected",
        "{view_a}"
    );
    assert!(view_a["child_node_ids"].is_null(), "{view_a}");
    let view_b = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(view_b["status"], "succeeded", "{view_b}");
    assert_eq!(view_b["job_id"], json!(b_job), "{view_b}");
    assert_eq!(
        sorted_strings(&view_b["child_node_ids"]),
        str_vec(&["b_child_1", "b_child_2"])
    );

    // Reusing sub-B's submission_id with a different request digest conflicts and does not
    // overwrite the original committed receipt or its query result.
    let mut conflict_req = b_req.clone();
    conflict_req.request_digest = Some("5".repeat(64));
    conflict_req.now = NOW + 40.0;
    let conflict = repo.commit_decomposition(&conflict_req).await;
    assert!(
        matches!(conflict, Err(DataError::Conflict(_))),
        "{conflict:?}"
    );
    let view_b_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "m1", 5, "sub-B"),
    )
    .await;
    assert_eq!(
        view_b_after, view_b,
        "conflicting replay must not mutate queried result"
    );

    // Case C: same submission_id string under an earlier lease_epoch vs a later lease_epoch.
    let old_epoch_job = reserve_job(
        &repo,
        42,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        3,
        "reused-sub",
        None,
    )
    .await;
    repo.complete_external_job(
        &old_epoch_job, "{}",
        &json!({"ok": false, "execution_class": "TRANSPORT", "retryable": true, "error": "epoch 3 timeout"}).to_string(),
        false,
        NOW + 15.0,
    )
    .await
    .unwrap()
    .expect("epoch 3 job failed");
    let epoch3_before = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(epoch3_before["status"], "failed");
    assert_eq!(epoch3_before["job_id"], json!(old_epoch_job));

    // Simulate lease release + re-claim advancing lease_epoch from 3 to 4 on node k.
    sqlx::query(
        "UPDATE nodes SET lease_epoch = 4, status = 'LEASED', claimed_by = 'Ada', \
         lease_expires_at = $1 WHERE node_id = 'k'",
    )
    .bind(EXPIRY)
    .execute(pool.pool())
    .await
    .unwrap();
    let new_epoch_job = reserve_job(
        &repo,
        43,
        "submit_refinement",
        "t",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        None,
    )
    .await;
    let new_req = decomp_req(
        "submit_refinement",
        "k",
        "Ada",
        "Ada",
        4,
        "reused-sub",
        &["e4_child_x", "e4_child_y"],
        &[],
        &"6".repeat(64),
    );
    repo.commit_decomposition_and_complete_job(&new_req, &new_epoch_job, "{}", None, NOW + 50.0)
        .await
        .expect("epoch 4 decomposition commits");

    let epoch4_view = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 4, "reused-sub"),
    )
    .await;
    assert_eq!(epoch4_view["status"], "succeeded", "{epoch4_view}");
    assert_eq!(epoch4_view["job_id"], json!(new_epoch_job));
    assert_eq!(
        sorted_strings(&epoch4_view["child_node_ids"]),
        str_vec(&["e4_child_x", "e4_child_y"])
    );

    // Querying original epoch 3 is unaffected by epoch 4 job or current node state.
    let epoch3_after = query_status(
        &service,
        &ada,
        sub_args("submit_refinement", "k", 3, "reused-sub"),
    )
    .await;
    assert_eq!(
        epoch3_after, epoch3_before,
        "epoch 4 submission must not overwrite epoch 3 result"
    );

    pool.close().await;
    cleanup.finish().await;
}
