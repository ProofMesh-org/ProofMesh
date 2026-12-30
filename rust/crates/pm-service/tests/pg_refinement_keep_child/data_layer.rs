fn child(node_id: &str, difficulty: &str) -> ChildNodeSpec {
    let statement = match node_id {
        "c1" => "0 + 1 = 1",
        "c2" => "1 + 1 = 2",
        _ => "1 + 2 = 3",
    };
    ChildNodeSpec {
        node_id: node_id.into(),
        statement: statement.into(),
        difficulty: difficulty.into(),
        ..Default::default()
    }
}

fn data_request(
    task_root: &str,
    shared: &str,
    allowed_tiers: &[&str],
) -> CommitDecompositionRequest {
    CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: task_root.into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(2),
        expected_version: Some(1),
        glue_proof: "True".into(),
        glue_helpers: String::new(),
        parent_imports: Vec::new(),
        children: vec![child("c1", "hard"), child("c2", "normal")],
        shared_child_ids: vec![shared.into()],
        keep_child_id: Some("c1".into()),
        keep_fallback: "rollback".into(),
        allowed_tiers: allowed_tiers.iter().map(|t| (*t).to_string()).collect(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 600.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 0,
        output_tokens: 0,
        total_tokens: 0,
        submission_id: Some("data-ref-1".into()),
        request_digest: Some("a".repeat(64)),
        now: NOW,
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_child_tier_rollback_and_receipt_replay() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    sqlx::query("UPDATE nodes SET min_tier='A' WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let shared_before: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();

    // The hard child inherits root's A min tier, which is not in allowed_tiers:
    // the default rollback aborts with a refinement-specific message and leaves
    // the parent, shared node, and receipt set untouched.
    let rejected = data_request("root", "sh", &["S"]);
    let err = repo
        .commit_decomposition(&rejected)
        .await
        .expect_err("tier mismatch must roll back the refinement");
    let message = err.to_string();
    assert!(message.contains("KEEP_TIER_CHANGED"), "{message}");
    assert!(message.contains("refinement rolled back"), "{message}");
    assert!(message.contains("retry without keep_child_id"), "{message}");
    assert!(!message.contains("keep_fallback=open"), "{message}");
    assert!(!message.contains("keep_hole"), "{message}");
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0));

    // Without the tier restriction the same request commits atomically and
    // records the kept node/epoch on the receipt.
    let accepted = data_request("root", "sh", &[]);
    let outcome = repo
        .commit_decomposition(&accepted)
        .await
        .expect("refinement keep_child_id commits");
    let kept = outcome.kept_claim.as_ref().expect("kept claim leased");
    assert_eq!(kept.node_id, "c1");
    assert_eq!(kept.claimed_by, "Ada:1");
    assert_eq!(kept.lease_epoch, 1);
    assert_eq!(outcome.keep_status, None);
    let receipt: (String, Option<String>, Option<i32>) =
        sqlx::query_as("SELECT request_digest, kept_node_id, kept_epoch FROM submission_receipts")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(receipt.0, "a".repeat(64));
    assert_eq!(receipt.1.as_deref(), Some("c1"));
    assert_eq!(receipt.2, Some(1));
    let shared_after: (String, Option<String>, i32, Option<f64>) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch, lease_expires_at FROM nodes WHERE node_id='sh'",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(shared_before, shared_after);

    // Replaying the identical request returns the stored receipt with
    // `replayed=true` and creates neither nodes nor another retained lease.
    let replayed = repo
        .commit_decomposition(&accepted)
        .await
        .expect("identical refinement request replays");
    assert!(replayed.replayed);
    assert_eq!(
        replayed.kept_claim.as_ref().map(|c| c.node_id.as_str()),
        Some("c1")
    );
    assert_eq!(replayed.kept_claim.as_ref().map(|c| c.lease_epoch), Some(1));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes), (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM contribution_sessions WHERE node_id='c1')",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (4, 1, 1));
    let kept_epoch: (i32, Option<String>) =
        sqlx::query_as("SELECT lease_epoch, claimed_by FROM nodes WHERE node_id='c1'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(kept_epoch, (1, Some("Ada:1".into())));

    pool.close().await;
    cleanup.finish().await;
}

fn ordinary_claim(node_id: &str) -> ClaimNodeRequest {
    ClaimNodeRequest {
        node_id: node_id.into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_ttl_seconds: 600.0,
        now: NOW,
        ..Default::default()
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_rechecks_task_and_new_sibling_before_leasing() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports,status,parent_node_id) VALUES
         ('root','t','2 + 2 = 4','[]','OPEN',NULL),
         ('sh','t','2 < 3','[]','DECOMPOSED',NULL),
         ('leaf','t','3 < 4','[]','VERIFIED','sh')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let lease = repo
        .claim_node(&ordinary_claim("root"), &|_| false)
        .await
        .unwrap();
    let mut req = data_request("root", "sh", &[]);
    req.lease_epoch = Some(lease.lease_epoch);
    req.keep_child_id = Some("c2".into());

    for (status, enabled, dependency, reason) in [
        ("ACTIVE", 0, "leaf", "TASK_DISPATCH_DISABLED"),
        ("ARCHIVED", 1, "leaf", "TASK_DISPATCH_DISABLED"),
        ("ACTIVE", 1, "c1", "DEPENDENCIES_NOT_READY"),
    ] {
        sqlx::query("UPDATE tasks SET status=$1, dispatch_enabled=$2 WHERE task_id='t'")
            .bind(status)
            .bind(enabled)
            .execute(pool.pool())
            .await
            .unwrap();
        req.children[1].depends_on = vec![dependency.into()];
        let err = repo.commit_decomposition(&req).await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        let unchanged: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes n JOIN contribution_sessions s USING(node_id,lease_epoch)
                    WHERE n.node_id='root' AND n.status='LEASED' AND n.claimed_by='Ada:1'
                    AND n.lease_epoch=$1 AND s.outcome='ACTIVE' AND s.ended_at IS NULL)
             AND NOT EXISTS(SELECT 1 FROM nodes WHERE node_id IN ('c1','c2'))
             AND NOT EXISTS(SELECT 1 FROM node_edges)
             AND NOT EXISTS(SELECT 1 FROM submission_receipts)",
        )
        .bind(lease.lease_epoch)
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(unchanged, "partial commit on {reason}");
    }

    req.children[1].depends_on = vec!["leaf".into(), "sh".into()];
    let kept = repo
        .commit_decomposition(&req)
        .await
        .unwrap()
        .kept_claim
        .unwrap();
    assert_eq!(kept.node_id, "c2");
    assert_eq!(kept.status, "LEASED");
    assert_eq!(kept.depends_on, req.children[1].depends_on);
    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn data_layer_skeleton_open_fallback_leaves_no_lease_until_ordinary_claim_is_eligible() {
    for (paused, reason, ordinary_reason) in [
        (true, "TASK_DISPATCH_DISABLED", "task dispatch is disabled"),
        (
            false,
            "DEPENDENCIES_NOT_READY",
            "node dependencies are not yet",
        ),
    ] {
        let Some((pool, cleanup)) = fixture().await else {
            return;
        };
        insert_task(&pool, "t").await;
        insert_leased(&pool, "t", "root", "Ada:1", 2).await;
        insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
        let repo = PgRepositories::new(pool.clone());
        let mut req = data_request("root", "sh", &[]);
        req.operation = "submit_skeleton".into();
        req.shared_child_ids.clear();
        if paused {
            sqlx::query("UPDATE tasks SET dispatch_enabled=0 WHERE task_id='t'")
                .execute(pool.pool())
                .await
                .unwrap();
        } else {
            // A skeleton hole may select only the parent's declared dependencies.
            sqlx::query(r#"UPDATE nodes SET depends_on='["sh"]' WHERE node_id='root'"#)
                .execute(pool.pool())
                .await
                .unwrap();
            req.children[0].depends_on.push("sh".into());
        }
        let err = repo.commit_decomposition(&req).await.unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
        req.keep_fallback = "open".into();
        let outcome = repo.commit_decomposition(&req).await.unwrap();
        assert!(outcome.kept_claim.is_none());
        assert_eq!(outcome.keep_status.as_deref(), Some("OPEN"));
        assert_eq!(outcome.keep_reason.as_deref(), Some(reason));
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nodes WHERE node_id='c1' AND status='OPEN'
                    AND claimed_by IS NULL AND lease_epoch=0 AND lease_expires_at IS NULL)
             AND NOT EXISTS(SELECT 1 FROM contribution_sessions WHERE node_id='c1')
             AND EXISTS(SELECT 1 FROM submission_receipts WHERE kept_node_id IS NULL AND kept_epoch IS NULL)",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert!(open, "unexpected retained lease on {reason}");
        let claim = ordinary_claim("c1");
        let err = repo.claim_node(&claim, &|_| false).await.unwrap_err();
        assert!(err.to_string().contains(ordinary_reason), "{err}");

        sqlx::query(if paused {
            "UPDATE tasks SET dispatch_enabled=1 WHERE task_id='t'"
        } else {
            "UPDATE nodes SET status='VERIFIED',claimed_by=NULL,lease_expires_at=NULL WHERE node_id='sh'"
        })
        .execute(pool.pool())
        .await
        .unwrap();
        let replay = repo.commit_decomposition(&req).await.unwrap();
        assert!(replay.replayed && replay.kept_claim.is_none());
        assert_eq!(replay.keep_reason.as_deref(), Some(reason));
        let lease = repo.claim_node(&claim, &|_| false).await.unwrap();
        assert_eq!(lease.lease_epoch, 1);
        pool.close().await;
        cleanup.finish().await;
    }
}

#[tokio::test]
async fn data_layer_refinement_keep_child_rejects_shared_child_reference() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    let repo = PgRepositories::new(pool.clone());
    let mut req = data_request("root", "sh", &[]);
    req.keep_child_id = Some("sh".into());
    let err = repo
        .commit_decomposition(&req)
        .await
        .expect_err("a shared child cannot be retained as a new child lease");
    assert!(
        err.to_string()
            .contains("keep_child_id must name a newly created child, not a shared child"),
        "{err}"
    );
    let parent: (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
         (SELECT count(*) FROM submission_receipts), \
         (SELECT count(*) FROM nodes WHERE node_id='sh' AND status='LEASED' AND claimed_by='Bob:1' AND lease_epoch=5)",
    )
    .fetch_one(pool.pool())
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 1));

    pool.close().await;
    cleanup.finish().await;
}

#[tokio::test]
async fn data_layer_keep_fallback_fails_closed_and_skeleton_open_still_works() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    insert_task(&pool, "t").await;
    insert_leased(&pool, "t", "root", "Ada:1", 2).await;
    insert_leased(&pool, "t", "sh", "Bob:1", 5).await;
    let repo = PgRepositories::new(pool.clone());

    for (fallback, operation) in [
        ("bogus", "submit_refinement"),
        ("open", "submit_refinement"),
    ] {
        let mut req = data_request("root", "sh", &[]);
        req.operation = operation.into();
        req.keep_fallback = fallback.into();
        let err = repo
            .commit_decomposition(&req)
            .await
            .expect_err("an illegal keep_fallback must fail closed");
        assert!(err.to_string().contains("invalid keep_fallback"), "{err}");
        let parent: (String, Option<String>, i32) = sqlx::query_as(
            "SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id='root'",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(parent, ("LEASED".to_string(), Some("Ada:1".to_string()), 2));
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM nodes WHERE node_id IN ('c1','c2')), \
             (SELECT count(*) FROM submission_receipts), \
             (SELECT count(*) FROM contribution_sessions WHERE node_id IN ('c1','c2'))",
        )
        .fetch_one(pool.pool())
        .await
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
    }

    // The legal skeleton fallback=open path is unchanged.
    let mut skeleton = data_request("root", "sh", &[]);
    skeleton.operation = "submit_skeleton".into();
    skeleton.keep_fallback = "open".into();
    skeleton.submission_id = Some("data-skel-1".into());
    let outcome = repo
        .commit_decomposition(&skeleton)
        .await
        .expect("legal skeleton keep_fallback=open still commits");
    let kept = outcome.kept_claim.as_ref().expect("kept claim leased");
    assert_eq!(kept.node_id, "c1");
    assert_eq!(kept.claimed_by, "Ada:1");
    assert_eq!(outcome.keep_status, None);

    pool.close().await;
    cleanup.finish().await;
}
