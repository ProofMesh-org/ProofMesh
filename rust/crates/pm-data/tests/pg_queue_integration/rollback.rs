#[tokio::test]
async fn commit_decomposition_child_conflict_rolls_back_prior_children_and_parent() {
    let Some(f) = queue_cas_fixture("pm_dec_rb", 4).await else {
        return;
    };
    let t0 = 1_700_300_000.0;
    f.insert_task("t-dec").await;
    f.insert_task("t-dec-other").await;
    // Use distinct non-implication statements so graph split passes reflector checks.
    sqlx::query("INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status) VALUES ('parent-p', 't-dec', 'theorem root_t : P → Q', '[\"Mathlib\"]', 'normal', 'OPEN')")
        .execute(f.pool.pool()).await.unwrap();
    sqlx::query("INSERT INTO nodes(node_id, task_id, statement, imports, difficulty, status) VALUES ('existing-child', 't-dec-other', 'theorem other : S → R', '[\"Mathlib\"]', 'normal', 'OPEN')")
        .execute(f.pool.pool()).await.unwrap();
    let lp = f.claim("parent-p", "Ada:1", "Ada", t0).await;

    let children = [
        ChildNodeSpec {
            node_id: "new_c1".into(),
            statement: "theorem c1 : P".into(),
            difficulty: "normal".into(),
            ..Default::default()
        },
        ChildNodeSpec {
            node_id: "existing-child".into(),
            statement: "theorem c2 : Q → R".into(),
            difficulty: "normal".into(),
            ..Default::default()
        },
    ];
    let req = CommitDecompositionRequest {
        operation: "submit_refinement".into(),
        parent_node_id: "parent-p".into(),
        agent_id: "Ada:1".into(),
        member_key: "Ada".into(),
        lease_epoch: Some(lp.lease_epoch),
        expected_version: Some(lp.version),
        glue_proof: "by constructor".into(),
        glue_helpers: String::new(),
        parent_imports: vec!["Mathlib".into()],
        children: children.to_vec(),
        shared_child_ids: Vec::new(),
        keep_child_id: None,
        keep_fallback: "rollback".into(),
        allowed_tiers: Vec::new(),
        max_active_leases_per_member: None,
        lease_ttl_seconds: 1500.0,
        initial_activity_ttl_seconds: 600.0,
        input_tokens: 10,
        output_tokens: 5,
        total_tokens: 15,
        submission_id: Some("decomp-1".into()),
        request_digest: Some("d".repeat(64)),
        now: t0 + 10.0,
    };

    let res = f.repo.commit_decomposition(&req).await;
    assert!(
        matches!(res, Err(DataError::Conflict(ref m)) if m.contains("already exists")),
        "expected second-child conflict from insert loop, got {res:?}"
    );

    let new_c1_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE node_id = 'new_c1'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(
        new_c1_count, 0,
        "first inserted child must roll back when second child conflicts"
    );
    let parent: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status, claimed_by, lease_epoch FROM nodes WHERE node_id = 'parent-p'",
    )
    .fetch_one(f.pool.pool())
    .await
    .unwrap();
    assert_eq!(
        parent,
        ("LEASED".into(), Some("Ada:1".into()), lp.lease_epoch)
    );
    assert_eq!(
        f.session_tokens("parent-p", lp.lease_epoch).await.0,
        "ACTIVE"
    );
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM submission_receipts WHERE node_id = 'parent-p' AND submission_id = 'decomp-1'")
        .fetch_one(f.pool.pool()).await.unwrap();
    assert_eq!(receipts, 0);
    let child_edges: i64 =
        sqlx::query_scalar("SELECT count(*) FROM nodes WHERE parent_node_id = 'parent-p'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(child_edges, 0);

    f.cleanup().await;
}

#[tokio::test]
async fn post_note_enforces_500_cap_under_concurrency_and_node_ownership() {
    let Some(f) = queue_cas_fixture("pm_notes", 6).await else {
        return;
    };
    let t0 = 1_700_400_000.0;
    f.insert_task("t-notes").await;
    f.insert_task("t-other").await;
    f.insert_open_node("t-notes", "n-notes").await;
    f.insert_open_node("t-other", "n-other").await;

    sqlx::query(
        "INSERT INTO task_notes(task_id, node_id, author_member, author_role, kind, authority, content, created_at)
         SELECT 't-notes', 'n-notes', 'Ada', 'prover', 'note', 'member', 'prefill ' || g, $1 FROM generate_series(1, 499) g",
    )
    .bind(t0)
    .execute(f.pool.pool())
    .await
    .unwrap();

    let mut handles = Vec::new();
    for i in 0..4usize {
        let repo = f.repo.clone();
        handles.push(tokio::spawn(async move {
            repo.post_note(&PostNoteRequest {
                task_id: "t-notes".into(),
                node_id: Some("n-notes".into()),
                author_member: "Ada".into(),
                actor_member_id: Some("Ada".into()),
                author_role: "prover".into(),
                kind: "note".into(),
                authority: "member".into(),
                content: format!("concurrent note {i}"),
                now: t0 + i as f64,
            })
            .await
        }));
    }
    let mut ok_count = 0;
    let mut conflicts = 0;
    for h in handles {
        match h.await.unwrap() {
            Ok(rec) => {
                ok_count += 1;
                assert!(rec.content.starts_with("concurrent note "));
            }
            Err(DataError::Conflict(ref msg)) => {
                conflicts += 1;
                assert!(
                    msg.contains("500"),
                    "conflict message names the 500 cap: {msg}"
                );
            }
            Err(other) => panic!("unexpected post_note error: {other:?}"),
        }
    }
    assert_eq!(
        ok_count, 1,
        "499 prefilled + 4 concurrent -> exactly 1 succeeds"
    );
    assert_eq!(conflicts, 3);
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task_notes WHERE task_id = 't-notes'")
            .fetch_one(f.pool.pool())
            .await
            .unwrap();
    assert_eq!(count, 500);

    // Cross-task node_id returns NotFound and does not write a row.
    let cross = PostNoteRequest {
        task_id: "t-notes".into(),
        node_id: Some("n-other".into()),
        author_member: "Bob".into(),
        actor_member_id: Some("Bob".into()),
        author_role: "prover".into(),
        kind: "note".into(),
        authority: "member".into(),
        content: "cross task note".into(),
        now: t0 + 10.0,
    };
    assert!(matches!(
        f.repo.post_note(&cross).await,
        Err(DataError::NotFound(_))
    ));

    f.cleanup().await;
}
