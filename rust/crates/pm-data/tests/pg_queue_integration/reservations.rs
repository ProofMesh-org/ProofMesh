#[tokio::test]
async fn inline_plan_preparation_defers_lease_activity_until_fallback_acceptance() {
    let Some(f) = queue_cas_fixture("pm_ext_inline", 2).await else {
        return;
    };
    f.insert_task("t").await;
    f.insert_open_node("t", "n").await;
    let lease = f.claim("n", "Ada:1", "Ada", 100.).await;
    let mut req = external_reserve_req(
        "submit_refinement",
        &format!("vj_{:032x}", 1),
        "n",
        "t",
        "Ada:1",
        "Ada",
        lease.lease_epoch,
        lease.version,
        "sub",
        110.,
    );
    req.verifier_request_id = "pending-inline".into();
    let job = f.repo.reserve_external_job(&req).await.unwrap().record;
    let inline = f
        .repo
        .replace_decomposition_plan(
            &job,
            &job.verifier_request_id,
            r#"{"plan":"inline"}"#,
            "{}",
            111.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.lease_deadlines("n").await, (700., Some(700.)));
    f.repo
        .replace_decomposition_plan(
            &inline,
            "pmjob-original",
            &req.verifier_request_json,
            &req.payload_json,
            115.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        f.lease_deadlines("n").await,
        (job.created_at + req.lease_ttl_seconds, None)
    );
    f.cleanup().await;
}

#[tokio::test]
async fn reserve_external_job_guards_budget_and_abort_compensate() {
    let Some(f) = queue_cas_fixture("pm_ext_res", 4).await else {
        return;
    };
    let t0 = 1_700_200_000.0;
    f.insert_task("t-res").await;
    f.insert_open_node("t-res", "n-res").await;

    // Default claim has no max_verify_attempts; pin session_deadline_at and max_verify_attempts = 2.
    let lease = f.claim("n-res", "Ada:1", "Ada", t0).await;
    let session_deadline = t0 + 700.0; // lease_exp = t0 + 600; proposed reserve expiry = t0 + 1200 > session_deadline
    sqlx::query("UPDATE nodes SET max_verify_attempts = 2, session_deadline_at = $1 WHERE node_id = 'n-res'")
        .bind(session_deadline)
        .execute(f.pool.pool())
        .await
        .unwrap();
    let epoch = lease.lease_epoch;
    let ver = lease.version;

    // Five negative cases on a fresh node state (used = 0 first, then used = max for budget check).
    type RejectCase<'a> = (&'a str, i32, i32, &'a str, f64);
    let cases: Vec<RejectCase<'_>> = vec![
        ("wrong-epoch", epoch + 1, ver, "Ada:1", t0 + 5.0),
        ("wrong-ver", epoch, ver + 1, "Ada:1", t0 + 5.0),
        ("expired-now", epoch, ver, "Ada:1", t0 + 601.0),
        ("wrong-agent", epoch, ver, "Bob:2", t0 + 5.0),
    ];
    for (label, ep, node_ver, agent, now) in cases {
        let jid = format!("vj_{:032x}", label.len());
        let mut r = external_reserve_req(
            "verify_draft",
            &jid,
            "n-res",
            "t-res",
            agent,
            "Ada",
            ep,
            node_ver,
            "sub-rej",
            now,
        );
        r.request_digest = format!("{:064x}", now as u64);
        let err = f.repo.reserve_external_job(&r).await.expect_err(label);
        assert!(
            matches!(err, DataError::Conflict(_)),
            "{label} expected Conflict, got {err:?}"
        );
    }
    // Over-budget rejection: set used == max == 2.
    sqlx::query("UPDATE nodes SET verify_attempts_used = 2 WHERE node_id = 'n-res'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let over = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc001),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-over",
        t0 + 10.0,
    );
    assert!(matches!(
        f.repo.reserve_external_job(&over).await,
        Err(DataError::Conflict(ref m)) if m.contains("max_verify_attempts")
    ));

    // All five rejections wrote zero job rows and left budget/session untouched.
    let jobs_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM external_verification_jobs WHERE node_id = 'n-res'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(jobs_count, 0);
    assert_eq!(f.verify_attempts_used("n-res").await, 2);
    let init_dl: Option<f64> = sqlx::query_scalar(
        "SELECT initial_activity_deadline_at FROM nodes WHERE node_id = 'n-res'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        init_dl,
        Some(t0 + 600.0),
        "rejected reservations must not clear initial_activity_deadline_at"
    );

    // Reserve an attempt but defer lease activity until the verifier accepts.
    sqlx::query("UPDATE nodes SET verify_attempts_used = 0 WHERE node_id = 'n-res'")
        .execute(f.pool.pool())
        .await
        .unwrap();
    let mut ok_req = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc002),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-ok",
        t0 + 10.0,
    );
    ok_req.verifier_request_id = "pending-first".into();
    let reserved = f.repo.reserve_external_job(&ok_req).await.unwrap();
    assert!(reserved.inserted);
    assert_eq!(f.verify_attempts_used("n-res").await, 1);
    let initial = (t0 + 600., Some(t0 + 600.));
    assert_eq!(f.lease_deadlines("n-res").await, initial);
    // Losing the envelope CAS must roll back the entire attempted acknowledgement.
    assert!(f
        .repo
        .attach_external_job_request(&ok_req.job_id, "req-first", "wrong", t0 + 11.)
        .await
        .unwrap()
        .is_none());
    assert_eq!(f.lease_deadlines("n-res").await, initial);

    // abort_reserved_external_job deletes pending job and decrements verify_attempts_used back.
    f.repo
        .abort_reserved_external_job(&ok_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert_eq!(f.verify_attempts_used("n-res").await, 0);
    assert!(f
        .repo
        .get_external_job(&ok_req.job_id)
        .await
        .unwrap()
        .is_none());

    assert_eq!(f.lease_deadlines("n-res").await, initial);

    // An accepted job caps the expiry at the session deadline and is no longer abortable.
    let mut done_req = external_reserve_req(
        "verify_draft",
        &format!("vj_{:032x}", 0xc003),
        "n-res",
        "t-res",
        "Ada:1",
        "Ada",
        epoch,
        ver,
        "sub-done",
        t0 + 20.0,
    );
    done_req.verifier_request_id = "pending-second".into();
    f.repo.reserve_external_job(&done_req).await.unwrap();
    f.repo
        .attach_external_job_request(
            &done_req.job_id,
            "req-second",
            &done_req.verifier_request_json,
            t0 + 21.,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.lease_deadlines("n-res").await, (session_deadline, None));
    f.repo
        .abort_reserved_external_job(&done_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert_eq!(f.verify_attempts_used("n-res").await, 1);
    f.repo
        .complete_external_job(
            &done_req.job_id,
            &done_req.verifier_request_json,
            "{\"ok\":true,\"verified\":true}",
            false,
            t0 + 21.0,
        )
        .await
        .unwrap();
    f.repo
        .abort_reserved_external_job(&done_req.job_id, "n-res", epoch)
        .await
        .unwrap();
    assert!(f
        .repo
        .get_external_job(&done_req.job_id)
        .await
        .unwrap()
        .is_some());
    assert_eq!(f.verify_attempts_used("n-res").await, 1);

    f.cleanup().await;
}
