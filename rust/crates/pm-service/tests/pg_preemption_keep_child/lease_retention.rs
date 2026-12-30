#[tokio::test]
async fn unmet_dependency_rolls_back_refinement_but_skeleton_can_open() {
    let Some(f) = Fixture::new().await else {
        return;
    };
    f.request_parent().await;
    sqlx::raw_sql(
        r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t','dep','OPEN','4 < 5','[]');
           UPDATE nodes SET depends_on='["dep"]' WHERE node_id='root'"#,
    )
    .execute(f.pool.pool())
    .await
    .unwrap();
    let mut split = refinement(REQUEST + 1.);
    split.children[0].depends_on.push("dep".into());
    let err = f.repo.commit_decomposition(&split).await.unwrap_err();
    assert!(
        matches!(err, DataError::Conflict(msg) if msg.contains("DEPENDENCIES_NOT_READY") && msg.contains("refinement rolled back"))
    );
    let unchanged: bool = sqlx::query_scalar(
        "SELECT status='LEASED' AND claimed_by='Ada:1' AND lease_started_at=$1
           AND NOT EXISTS (SELECT 1 FROM nodes WHERE node_id='child')
           AND NOT EXISTS (SELECT 1 FROM submission_receipts)
         FROM nodes WHERE node_id='root'",
    )
    .bind(START)
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert!(unchanged);
    f.assert_request("PENDING").await;

    split.operation = "submit_skeleton".into();
    split.shared_child_ids.clear();
    split.children[0].hole_name = Some("h".into());
    split.keep_fallback = "open".into();
    let result = f.repo.commit_decomposition(&split).await.unwrap();
    assert!(result.kept_claim.is_none());
    assert_eq!(result.keep_status.as_deref(), Some("OPEN"));
    assert_eq!(
        result.keep_reason.as_deref(),
        Some("DEPENDENCIES_NOT_READY")
    );
    let open: bool = sqlx::query_scalar(
        "SELECT status='OPEN' AND claimed_by IS NULL AND lease_started_at IS NULL
           AND lease_expires_at IS NULL AND lease_epoch=0
           AND NOT EXISTS (SELECT 1 FROM contribution_sessions WHERE node_id='child')
           AND EXISTS (SELECT 1 FROM submission_receipts WHERE kept_node_id IS NULL AND kept_epoch IS NULL)
         FROM nodes WHERE node_id='child'",
    ).fetch_one(f.pool.pool()).await.unwrap();
    assert!(open);
    f.finish().await;
}

#[tokio::test]
async fn expired_or_stale_parent_request_cannot_displace_the_current_holder() {
    for changed in [false, true] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        f.request_parent().await;
        let now = if changed { TRANSFER } else { TRANSFER + 101. };
        let mut split = refinement(now + 1.);
        let mut start = START;
        if changed {
            f.repo
                .save_checkpoint(&SaveCheckpointRequest {
                    node_id: "root".into(),
                    member_key: "Ada".into(),
                    agent_id: "Ada:1".into(),
                    lease_epoch: Some(1),
                    now: REQUEST + 1.,
                    release: true,
                    ..Default::default()
                })
                .await
                .unwrap();
            start = REQUEST + 2.;
            let next = claim("root", "Cara", start);
            let lease = f.repo.claim_node(&next, &|_| false).await.unwrap();
            assert!(lease.lease_epoch > 1);
            split.lease_epoch = Some(lease.lease_epoch);
            split.agent_id = next.agent_id;
            split.member_key = next.member_key;
        }
        let err = f
            .repo
            .execute_preemption(&claim("root", "Bob", now), &|_| false)
            .await
            .unwrap_err();
        assert!(matches!(err, DataError::Conflict(_)));
        f.assert_request(if changed { "INVALIDATED" } else { "EXPIRED" })
            .await;
        f.repo.commit_decomposition(&split).await.unwrap();
        f.assert_kept("child", &split.agent_id, Some(start)).await;
        f.finish().await;
    }
}

#[tokio::test]
async fn replay_preserves_the_single_kept_lease_and_its_clock() {
    for legacy in [false, true] {
        let Some(f) = Fixture::new().await else {
            return;
        };
        if legacy {
            sqlx::query("UPDATE nodes SET lease_started_at=NULL WHERE node_id='root'")
                .execute(f.pool.pool())
                .await
                .unwrap();
        } else {
            f.request_parent().await;
        }
        let args = json!({
            "mode":"skeleton", "keep_hole":"h",
            "skeleton_proof":"by\n  have h : (4 = 2 + 2) ∧ True := by sorry\n  exact h.1.symm"
        });
        let first = decompose(&f.repo, args.clone(), REQUEST + 1.).await;
        assert!(!first.replayed);
        let kept = first.kept_claim.unwrap();
        assert_eq!(kept.lease_epoch, 1);
        let inherited = (!legacy).then_some(START);
        f.assert_kept(&kept.node_id, "Ada:1", inherited).await;
        let replay = decompose(&f.repo, args, TRANSFER).await;
        assert!(replay.replayed);
        assert_eq!(replay.kept_claim, Some(kept.clone()));
        f.assert_kept(&kept.node_id, "Ada:1", inherited).await;
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM nodes WHERE parent_node_id='root'),
                    (SELECT count(*) FROM contribution_sessions WHERE node_id=$1),
                    (SELECT count(*) FROM submission_receipts WHERE kept_node_id=$1 AND kept_epoch=1)",
        ).bind(&kept.node_id).fetch_one(f.pool.pool()).await.unwrap();
        assert_eq!(counts, (1, 1, 1));
        f.finish().await;
    }
}
