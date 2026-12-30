#[tokio::test]
async fn dispatch_guard_pins_accepted_work_until_owner_releases_and_tombstones_ids() {
    let Some(f) = Fixture::setup("dispatch_guard").await else {
        return;
    };
    f.init().await;
    f.run("a", claim(1, 0)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 1,
                lease_epoch: 1,
                request_id: "guard-submit".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "a".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "verified source".into(),
            },
        ),
    )
    .await
    .unwrap();
    let delivery: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&delivery, 1, Decision::Accepted))
        .await
        .unwrap();
    // The manifest has no auto-verify capability. Review alone remains sufficient.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pm_delivery_verifications")
            .fetch_one(f.pool.pool())
            .await
            .unwrap(),
        0
    );
    let sha: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&delivery)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let guard_id = "00112233-4455-4677-8899-aabbccddeeff";
    let guard = || {
        Action::DispatchGuard(
            "experiment".into(),
            DispatchGuard {
                guard_id: guard_id.into(),
                delivery_id: delivery.clone(),
                work_version: 1,
                lease_epoch: 1,
                manifest_version: "v1".into(),
                bench_id: "input".into(),
                kind: "test".into(),
                content_sha256: sha.clone(),
                evidence_level: None,
                ttl_secs: None,
            },
        )
    };
    let early_id = "10112233-4455-4677-8899-aabbccddeeff";
    assert_eq!(
        f.run(
            "owner",
            Action::ReleaseDispatchGuard("experiment".into(), early_id.into())
        )
        .await
        .unwrap(),
        json!({"guard_id":early_id,"active":false})
    );
    let delayed = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: early_id.into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(
        f.run("owner", delayed).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_guard_id_released"
    ));
    sqlx::query("UPDATE pm_work_items SET spec='{}'::jsonb WHERE project_id='demo' AND work_id='experiment'")
        .execute(f.pool.pool()).await.unwrap();
    let null_spec_guard = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: "30112233-4455-4677-8899-aabbccddeeff".into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(f.run("owner", null_spec_guard).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"));
    sqlx::query("UPDATE pm_work_items SET spec=jsonb_build_object('task_id','experiment') WHERE project_id='demo' AND work_id='experiment'")
        .execute(f.pool.pool()).await.unwrap();
    let acquired = f.run("owner", guard()).await.unwrap();
    assert_eq!(acquired["guard_id"], guard_id);
    assert_eq!(acquired["active"], true);
    assert!(acquired["expires_at"].is_string());
    let work_view = f
        .run("owner", Action::Work("experiment".into()))
        .await
        .unwrap();
    assert_eq!(work_view["active_dispatch_guard"]["guard_id"], guard_id);
    assert_eq!(work_view["active_dispatch_guard"]["delivery_id"], delivery);
    assert!(work_view["active_dispatch_guard"]["expires_at"].is_string());
    assert!(matches!(
        f.run("a", guard()).await,
        Err(DomainError::Forbidden(_))
    ));
    f.run("owner", new_work("other", None)).await.unwrap();
    assert!(matches!(
        f.run(
            "owner",
            Action::ReleaseDispatchGuard("other".into(), guard_id.into())
        )
        .await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        f.run("owner", claim(1, 1)).await,
        Err(DomainError::Conflict(ref code)) if code == "work_not_claimable"
    ));
    let release = || Action::ReleaseDispatchGuard("experiment".into(), guard_id.into());
    let (release_result, bind_result) = tokio::join!(
        f.run("owner", release()),
        f.run("owner", binding("input", 1, "v2", true))
    );
    assert_eq!(
        release_result.unwrap(),
        json!({"guard_id":guard_id,"active":false})
    );
    if bind_result.is_err() {
        assert!(
            matches!(bind_result, Err(DomainError::Conflict(ref code)) if code == "dispatch_guard_active")
        );
        f.run("owner", binding("input", 1, "v2", true))
            .await
            .unwrap();
    }
    assert_eq!(
        f.run("owner", release()).await.unwrap(),
        json!({"guard_id":guard_id,"active":false})
    );
    assert!(matches!(
        f.run("owner", guard()).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    let stale_manifest = Action::DispatchGuard(
        "experiment".into(),
        DispatchGuard {
            guard_id: "20112233-4455-4677-8899-aabbccddeeff".into(),
            delivery_id: delivery.clone(),
            work_version: 1,
            lease_epoch: 1,
            manifest_version: "v1".into(),
            bench_id: "input".into(),
            kind: "test".into(),
            content_sha256: sha.clone(),
            evidence_level: None,
            ttl_secs: None,
        },
    );
    assert!(matches!(
        f.run("owner", stale_manifest).await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));
    f.run("owner", binding("input", 2, "v2", false))
        .await
        .unwrap();
    f.finish().await;
}

#[tokio::test]
async fn dispatch_guard_allows_skipping_superseded_verification_and_returns_conflict_without_delivery(
) {
    let Some(f) = Fixture::setup("guard_verif").await else {
        return;
    };
    f.init().await;

    // 1. Work with no delivery yet MUST return Conflict("dispatch_target_not_current"), NOT NotFound.
    assert!(matches!(
        f.run(
            "owner",
            Action::DispatchGuard(
                "experiment".into(),
                DispatchGuard {
                    guard_id: "40112233-4455-4677-8899-aabbccddeeff".into(),
                    delivery_id: "del-nonexistent".into(),
                    work_version: 1,
                    lease_epoch: 1,
                    manifest_version: "v1".into(),
                    bench_id: "input".into(),
                    kind: "test".into(),
                    content_sha256: "b".repeat(64),
                    evidence_level: None,
                    ttl_secs: None,
                },
            ),
        )
        .await,
        Err(DomainError::Conflict(ref code)) if code == "dispatch_target_not_current"
    ));

    // 2. Submit v1 -> needs_revision (bumps work to v2), then submit v2 -> accepted.
    f.run("a", claim(1, 0)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 1,
                lease_epoch: 1,
                request_id: "req-v1".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "a".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "draft v1".into(),
            },
        ),
    )
    .await
    .unwrap();
    let d1: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment' AND version=1",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let sha1: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d1)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&d1, 1, Decision::NeedsRevision))
        .await
        .unwrap();

    // Re-claim at v2 (epoch 1 -> 2), submit v2, accept v2.
    f.run("a", claim(2, 1)).await.unwrap();
    f.run(
        "a",
        Action::Submit(
            "experiment".into(),
            Submission {
                work_version: 2,
                lease_epoch: 2,
                request_id: "req-v2".into(),
                kind: "report".into(),
                input_fingerprint: "fixture".into(),
                config_sha256: "b".repeat(64),
                evidence_level: "l2_merged".into(),
                content: "verified v2".into(),
            },
        ),
    )
    .await
    .unwrap();
    let d2: String = sqlx::query_scalar(
        "SELECT delivery_id FROM pm_deliveries WHERE project_id='demo' AND work_id='experiment' AND version=2",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    let sha2: String = sqlx::query_scalar(
        "SELECT content_sha256 FROM pm_deliveries WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    f.run("owner", review(&d2, 2, Decision::Accepted))
        .await
        .unwrap();

    // Seed pm_delivery_verifications rows for both old superseded d1 and current accepted d2.
    sqlx::query(
        "INSERT INTO pm_delivery_verifications
         (project_id, delivery_id, work_id, work_version, bench_id, manifest_version,
          delivery_kind, capability, delivery_content_sha256, dispatch_state, verification_status)
         VALUES
         ('demo', $1, 'experiment', 1, 'input', 'v1', 'report', 'lean_verify', $2, 'pending_dispatch', 'unverified'),
         ('demo', $3, 'experiment', 2, 'input', 'v1', 'report', 'lean_verify', $4, 'completed', 'verified')",
    )
    .bind(&d1)
    .bind(&sha1)
    .bind(&d2)
    .bind(&sha2)
    .execute(f.pool.pool())
    .await
    .unwrap();

    // Acquire guard on current delivery d2.
    let g2 = "50112233-4455-4677-8899-aabbccddeeff";
    f.run(
        "owner",
        Action::DispatchGuard(
            "experiment".into(),
            DispatchGuard {
                guard_id: g2.into(),
                delivery_id: d2.clone(),
                work_version: 2,
                lease_epoch: 2,
                manifest_version: "v1".into(),
                bench_id: "input".into(),
                kind: "test".into(),
                content_sha256: sha2.clone(),
                evidence_level: None,
                ttl_secs: None,
            },
        ),
    )
    .await
    .unwrap();

    // Mutating or deleting the GUARDED delivery d2's verification row MUST be blocked.
    assert!(sqlx::query(
        "UPDATE pm_delivery_verifications SET verification_status='failed' WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .execute(f.pool.pool())
    .await
    .is_err());
    assert!(sqlx::query(
        "DELETE FROM pm_delivery_verifications WHERE project_id='demo' AND delivery_id=$1",
    )
    .bind(&d2)
    .execute(f.pool.pool())
    .await
    .is_err());

    // Skipping/updating the SUPERSEDED delivery d1's verification row on the SAME work MUST succeed!
    let skipped = sqlx::query(
        "UPDATE pm_delivery_verifications v
         SET dispatch_state='skipped', verification_status='unverified', updated_at=clock_timestamp()
         FROM pm_deliveries d, pm_work_items w
         WHERE (d.project_id, d.delivery_id) = (v.project_id, v.delivery_id)
           AND (w.project_id, w.work_id) = (v.project_id, v.work_id)
           AND v.dispatch_state = 'pending_dispatch'
           AND (d.review_status = 'needs_revision' OR v.work_version <> w.version)",
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(skipped.rows_affected(), 1);

    f.run(
        "owner",
        Action::ReleaseDispatchGuard("experiment".into(), g2.into()),
    )
    .await
    .unwrap();
    f.finish().await;
}
