#[tokio::test]
async fn reclaimer_pages_guards_independently_of_a_locked_node_and_retries_busy_guards() {
    let Some(f) = Fixture::setup("guard_batches").await else {
        return;
    };
    f.init().await;
    sqlx::query(
        "WITH t AS (
             INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend)
             VALUES ('guard-test', 'Demo', 'True', '[]', 'lean') RETURNING task_id
         )
         INSERT INTO nodes(task_id, node_id, statement, imports, status, lease_expires_at)
         SELECT task_id, 'busy', 'True', '[]', 'LEASED', 999 FROM t",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "WITH items AS (
             INSERT INTO pm_work_items(
                 project_id, work_id, bench_id, manifest_version, kind, title, spec, created_by,
                 status, lease_epoch
             )
             SELECT 'demo', 'w' || i, 'input', 'v1', 'test', 'Test', '{}', 'owner', 'ACCEPTED', 1
             FROM generate_series(1, 132) i RETURNING work_id
         ), deliveries AS (
             INSERT INTO pm_deliveries(
                 project_id, work_id, version, author_id, lease_epoch, request_id, kind,
                 input_fingerprint, config_sha256, evidence_level, content, content_sha256,
                 review_status, reviewer_id, review_note
             )
             SELECT 'demo', work_id, 1, 'a', 1, work_id, 'report', 'fixture', repeat('a', 64),
                    'observation', 'test', repeat('b', 64), 'accepted', 'owner', 'ok'
             FROM items RETURNING delivery_id, work_id, content_sha256
         )
         INSERT INTO pm_project_dispatch_guards(
             guard_id, project_id, work_id, delivery_id, work_version, lease_epoch,
             manifest_version, bench_id, kind, content_sha256, active, acquired_at, expires_at
         )
         SELECT gen_random_uuid(), 'demo', work_id, delivery_id, 1, 1, 'v1', 'input', 'test',
                content_sha256, TRUE, now() - interval '2 hours',
                CASE work_id WHEN 'w131' THEN NULL WHEN 'w132' THEN now() + interval '1 hour'
                     ELSE now() - interval '1 hour' END
         FROM deliveries",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut busy = f.pool.begin_read_write().await.unwrap();
    sqlx::query("SELECT node_id FROM nodes WHERE node_id = 'busy' FOR UPDATE")
        .fetch_one(&mut *busy)
        .await
        .unwrap();
    sqlx::query(
        "SELECT 1 FROM pm_project_dispatch_guards WHERE expires_at < now()
         ORDER BY guard_id LIMIT 1 FOR UPDATE",
    )
    .fetch_one(&mut *busy)
    .await
    .unwrap();
    let sweep = || tokio::time::timeout(Duration::from_secs(5), f.repo.reclaim_if_leader(1000.0));
    let report = sweep().await.unwrap().unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_nodes, 0);
    assert_eq!(report.expired_dispatch_guards, 129);
    assert_eq!(sweep().await.unwrap().unwrap().total_reclaimed(), 0);
    busy.rollback().await.unwrap();
    let retried = sweep().await.unwrap().unwrap();
    assert_eq!(retried.expired_nodes, 1);
    assert_eq!(retried.expired_dispatch_guards, 1);
    let (expired, protected): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE NOT active AND release_reason = 'expired'
                                 AND released_at IS NOT NULL),
                count(*) FILTER (WHERE active AND work_id IN ('w131', 'w132'))
         FROM pm_project_dispatch_guards",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!((expired, protected), (130, 2));
    f.finish().await;
}

#[tokio::test]
async fn dispatch_guard_ttl_expiry_reclaim_force_release_and_seam05_auto_verify_unlock() {
    let Some(f) = Fixture::setup("guard_ttl").await else {
        return;
    };
    f.init().await;

    // 1. Bind an auto-verified non-Lean bench (`lab725:holdout-check`) allowing
    // `numerical` evidence and without requiring `spec.task_id == work_id`.
    let lab725_bind = Action::Bind(
        "lab725".into(),
        serde_json::from_value(json!({
            "expected_revision": 0,
            "enabled": true,
            "manifest": {
                "schema_version": 1,
                "bench_id": "lab725",
                "version": "v1",
                "display_name": "Lab 725",
                "work_kinds": {"holdout": {}},
                "delivery_kinds": {
                    "patch": {
                        "auto_verify_capability": "lab725:holdout-check",
                        "dispatch_evidence_levels": ["numerical"],
                        "require_spec_task_id_match": false
                    }
                }
            }
        }))
        .unwrap(),
    );
    f.run("owner", lab725_bind).await.unwrap();
    f.run(
        "owner",
        Action::CreateWork(NewWork {
            work_id: "w-725".into(),
            bench_id: "lab725".into(),
            manifest_version: "v1".into(),
            kind: "holdout".into(),
            title: "Holdout patch".into(),
            spec: json!({"problem": "p725"}),
            source: None,
            sources: Vec::new(),
        }),
    )
    .await
    .unwrap();
    f.run(
        "a",
        Action::Claim(
            "w-725".into(),
            Claim {
                work_version: 1,
                expected_epoch: 0,
            },
        ),
    )
    .await
    .unwrap();
    let submitted = f
        .run(
            "a",
            Action::Submit(
                "w-725".into(),
                Submission {
                    work_version: 1,
                    lease_epoch: 1,
                    request_id: "r-725".into(),
                    kind: "patch".into(),
                    input_fingerprint: "fp-725".into(),
                    config_sha256: "c".repeat(64),
                    evidence_level: "numerical".into(),
                    content: "patch body".into(),
                },
            ),
        )
        .await
        .unwrap();
    let d725 = submitted["delivery_id"].as_str().unwrap().to_string();
    let sha725 = submitted["content_sha256"].as_str().unwrap().to_string();
    f.run("owner", review(&d725, 1, Decision::Accepted))
        .await
        .unwrap();

    // Pending auto-verify must block dispatch guard acquisition.
    let g725 = "60112233-4455-4677-8899-aabbccddeeff";
    let make_g725 = |id: &str, ttl: Option<i64>| {
        Action::DispatchGuard(
            "w-725".into(),
            DispatchGuard {
                guard_id: id.into(),
                delivery_id: d725.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "lab725".into(),
                kind: "holdout".into(),
                content_sha256: sha725.clone(),
                evidence_level: Some("numerical".into()),
                ttl_secs: ttl,
            },
        )
    };
    assert!(matches!(
        f.run("owner", make_g725(g725, Some(120))).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));

    // X02 SEAM-05: non-`lean4:l1` auto-verified capabilities accept
    // `dispatch_state='completed' AND outcome='passed'` even while
    // `verification_status='unverified'`.
    let updated = sqlx::query(
        "UPDATE pm_delivery_verifications
         SET dispatch_state='completed', verification_status='unverified', outcome='passed'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d725)
    .execute(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let acquired = f.run("owner", make_g725(g725, Some(120))).await.unwrap();
    assert_eq!(acquired["guard_id"], g725);
    assert_eq!(acquired["active"], true);
    assert!(acquired["expires_at"].is_string());

    // 2. Expiring the guard lets the background reclaimer reap it and clears
    // `active_dispatch_guard` in work::get.
    sqlx::query(
        "UPDATE pm_project_dispatch_guards
         SET expires_at = acquired_at + interval '1 millisecond'
         WHERE guard_id = $1::uuid",
    )
    .bind(g725)
    .execute(f.pool.pool())
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    let report = f.repo.reclaim_if_leader(1000.0).await.unwrap();
    assert!(report.acquired_lock);
    assert_eq!(report.expired_dispatch_guards, 1);
    let (active, reason): (bool, Option<String>) = sqlx::query_as(
        "SELECT active, release_reason FROM pm_project_dispatch_guards WHERE guard_id=$1::uuid",
    )
    .bind(g725)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert!(!active);
    assert_eq!(reason.as_deref(), Some("expired"));
    let work_after_reclaim = f.run("owner", Action::Work("w-725".into())).await.unwrap();
    assert_eq!(work_after_reclaim["active_dispatch_guard"], Value::Null);

    // 3. TTL = 0 (`guard_ttl = None`) acquires an unbounded guard (`expires_at = null`),
    // and non-member host admin can force-release it EVEN during `host_maintenance = 1`.
    let g_unbounded = "61112233-4455-4677-8899-aabbccddeeff";
    let unbounded = f
        .run_as_with_guard_ttl("demo", Some("owner"), make_g725(g_unbounded, None), None)
        .await
        .unwrap();
    assert_eq!(unbounded["guard_id"], g_unbounded);
    assert_eq!(unbounded["expires_at"], Value::Null);

    sqlx::query(
        "INSERT INTO host_maintenance (singleton, enabled, updated_at)
         VALUES (1, 1, 100.0)
         ON CONFLICT (singleton) DO UPDATE SET enabled = 1, updated_at = 100.0",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let forced = f
        .run_as(
            "demo",
            Some("ops-admin"),
            Action::ForceReleaseDispatchGuard {
                work_id: "w-725".into(),
                guard_id: None,
                reason: "dispatcher crashed mid-flight".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(forced["guard_id"], g_unbounded);
    assert_eq!(forced["active"], false);
    assert_eq!(forced["release_reason"], "admin_force_released");
    assert_eq!(forced["release_note"], "dispatcher crashed mid-flight");
    assert_eq!(f.count("dispatch_guard.force_released").await, 1);

    sqlx::query("UPDATE host_maintenance SET enabled = 0, updated_at = 101.0 WHERE singleton = 1")
        .execute(f.pool.pool())
        .await
        .unwrap();

    // 4. X02 SEAM-05: `lean4:l1` STILL strictly requires `verification_status='verified'`
    // (a row with `dispatch_state='completed', outcome='passed', verification_status='unverified'`
    // MUST be rejected until `verification_status='verified'`).
    let lean_bind = Action::Bind(
        "lean-bench".into(),
        serde_json::from_value(json!({
            "expected_revision": 0,
            "enabled": true,
            "manifest": {
                "schema_version": 1,
                "bench_id": "lean-bench",
                "version": "v1",
                "display_name": "Lean Bench",
                "work_kinds": {"proof": {}},
                "delivery_kinds": {
                    "lean_proof": {
                        "auto_verify_capability": "lean4:l1"
                    }
                }
            }
        }))
        .unwrap(),
    );
    f.run("owner", lean_bind).await.unwrap();
    f.run(
        "owner",
        Action::CreateWork(NewWork {
            work_id: "w-lean".into(),
            bench_id: "lean-bench".into(),
            manifest_version: "v1".into(),
            kind: "proof".into(),
            title: "Lean proof".into(),
            spec: json!({"task_id": "w-lean"}),
            source: None,
            sources: Vec::new(),
        }),
    )
    .await
    .unwrap();
    f.run(
        "a",
        Action::Claim(
            "w-lean".into(),
            Claim {
                work_version: 1,
                expected_epoch: 0,
            },
        ),
    )
    .await
    .unwrap();
    let lean_sub = f
        .run(
            "a",
            Action::Submit(
                "w-lean".into(),
                Submission {
                    work_version: 1,
                    lease_epoch: 1,
                    request_id: "r-lean".into(),
                    kind: "lean_proof".into(),
                    input_fingerprint: "fp-lean".into(),
                    config_sha256: "d".repeat(64),
                    evidence_level: "l1_verified".into(),
                    content: "theorem t : True := trivial".into(),
                },
            ),
        )
        .await
        .unwrap();
    let d_lean = lean_sub["delivery_id"].as_str().unwrap().to_string();
    let sha_lean = lean_sub["content_sha256"].as_str().unwrap().to_string();
    f.run("owner", review(&d_lean, 1, Decision::Accepted))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET dispatch_state='completed', verification_status='unverified', outcome='passed'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d_lean)
    .execute(f.pool.pool())
    .await
    .unwrap();
    let make_lean_guard = |id: &str| {
        Action::DispatchGuard(
            "w-lean".into(),
            DispatchGuard {
                guard_id: id.into(),
                delivery_id: d_lean.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "lean-bench".into(),
                kind: "proof".into(),
                content_sha256: sha_lean.clone(),
                evidence_level: None,
                ttl_secs: Some(300),
            },
        )
    };
    assert!(matches!(
        f.run("owner", make_lean_guard("62112233-4455-4677-8899-aabbccddeeff")).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    sqlx::query(
        "UPDATE pm_delivery_verifications
         SET verification_status='verified'
         WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d_lean)
    .execute(f.pool.pool())
    .await
    .unwrap();
    let lean_ok = f
        .run(
            "owner",
            make_lean_guard("62112233-4455-4677-8899-aabbccddeeff"),
        )
        .await
        .unwrap();
    assert_eq!(lean_ok["active"], true);
    f.finish().await;
}
