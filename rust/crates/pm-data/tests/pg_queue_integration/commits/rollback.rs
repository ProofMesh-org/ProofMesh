async fn check_job_settlement_rollback(f: &QueueCasFixture, t0: f64) {
    // --- Part 3: rollback atomicity of commit_verified_proof_and_complete_job on non-Conflict failure ---
    f.insert_task("t-rb").await;
    f.insert_open_node("t-rb", "rb-leaf").await;
    let lr = f.claim("rb-leaf", "Ada:1", "Ada", t0).await;
    let job_id_rb = format!("vj_{:032x}", 777);
    let rres = f
        .repo
        .reserve_external_job(&external_reserve_req(
            "submit_proof",
            &job_id_rb,
            "rb-leaf",
            "t-rb",
            "Ada:1",
            "Ada",
            lr.lease_epoch,
            lr.version,
            "rb-sub",
            t0 + 1.0,
        ))
        .await
        .unwrap();
    assert!(rres.inserted);
    assert_eq!(f.verify_attempts_used("rb-leaf").await, 0);

    // Failing trigger on external_verification_jobs UPDATE makes the final job settle fail AFTER
    // node/session/receipt writes succeeded inside the savepoint; everything must roll back.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION fail_ext_job_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected job settle failure'; END; $$",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER trg_fail_ext_job_update BEFORE UPDATE ON external_verification_jobs
         FOR EACH ROW EXECUTE FUNCTION fail_ext_job_update()",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let commit_req_rb = verified_req(
        "rb-leaf",
        "Ada:1",
        "Ada",
        lr.lease_epoch,
        lr.version,
        "rb-sub",
        &rres.record.request_digest,
        t0 + 2.0,
    );
    let err = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 2.0,
        )
        .await
        .expect_err("trigger failure must fail the transaction");
    assert!(
        !matches!(err, DataError::Conflict(_)),
        "non-Conflict rollback path, got {err:?}"
    );

    let job_after = f.repo.get_external_job(&job_id_rb).await.unwrap().unwrap();
    assert!(
        job_after.pending,
        "job stays pending for retry after rollback"
    );
    assert_eq!(job_after.status, "QUEUED");
    assert!(job_after.result_json.is_none());
    let rb_node: (String, Option<String>) =
        sqlx::query_as("SELECT status, verified_body FROM nodes WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_node, ("VERIFYING".into(), None));
    assert_eq!(
        f.session_tokens("rb-leaf", lr.lease_epoch).await,
        ("ACTIVE".into(), 0, 0, 0)
    );
    let rb_receipts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(
        rb_receipts, 0,
        "no partial receipt survives rolled-back settlement"
    );
    let rb_verifs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verifications WHERE node_id = 'rb-leaf'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(rb_verifs, 0);

    sqlx::query("DROP TRIGGER trg_fail_ext_job_update ON external_verification_jobs")
        .execute(f.pool.pool())
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION fail_ext_job_update()")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // After dropping the trigger the same pending job settles cleanly (recovery control).
    let settled = f
        .repo
        .commit_verified_proof_and_complete_job(
            &commit_req_rb,
            &job_id_rb,
            "rb-sub",
            Some("worker-1"),
            t0 + 3.0,
        )
        .await
        .unwrap();
    assert!(!settled.pending);
    assert_eq!(settled.status, "DONE");
}
