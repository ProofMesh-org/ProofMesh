#[tokio::test]
async fn report_failure_falsification_corroboration_versions_and_idempotency() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return;
    };
    let schema = test_schema::create_and_migrate(&dsn, "pm_report_failure").await;
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    let repo = PgRepositories::new(pool.clone());

    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
           VALUES ('t1','Demo','True','[]','lean','owner');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','n_false','OPEN','False','[]'),
                  ('t1','n_stale','OPEN','False','[]'),
                  ('t1','n_nonfalse','OPEN','True','[]'),
                  ('t1','n_keep','OPEN','False','[]');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // 1. First STATEMENT_FALSE records normalized first_false_family + first_false_version,
    //    releases to OPEN, and closes contribution_sessions with outcome='FAILED_FALSE'.
    let l1 = claim(&repo, "n_false", "Ada", "Claude", 1000.0).await;
    let req1 = failure_req(
        &l1,
        "Ada",
        " Claude ",
        "STATEMENT_FALSE",
        true,
        Some("sub-1"),
        1010.0,
    );
    let out1 = repo.report_failure(&req1).await.unwrap();
    assert_eq!(out1.status, "OPEN");
    assert!(out1.released);
    assert!(!out1.replayed);
    assert_eq!(
        node_state(&pool, "n_false").await,
        ("OPEN".into(), 1, None, None, Some("claude".into()), Some(1))
    );
    assert_eq!(
        session_outcome(&pool, "n_false", l1.lease_epoch).await,
        "FAILED_FALSE"
    );

    // Idempotent replay of sub-1 returns cached outcome without mutating state or adding a row.
    let replay1 = repo.report_failure(&req1).await.unwrap();
    assert!(replay1.replayed);
    assert_eq!(replay1.failure_id, out1.failure_id);
    assert_eq!(replay1.status, "OPEN");
    assert_eq!(neg_cache_count(&pool, "n_false").await, 1);

    // 2. Same-family second STATEMENT_FALSE does NOT prematurely trigger NEEDS_REPLAN.
    let l2 = claim(&repo, "n_false", "Bea", "CLAUDE", 1020.0).await;
    let out2 = repo
        .report_failure(&failure_req(
            &l2,
            "Bea",
            "CLAUDE",
            "STATEMENT_FALSE",
            true,
            None,
            1030.0,
        ))
        .await
        .unwrap();
    assert_eq!(out2.status, "OPEN");
    assert_eq!(
        node_state(&pool, "n_false").await,
        ("OPEN".into(), 1, None, None, Some("claude".into()), Some(1))
    );
    assert_eq!(
        session_outcome(&pool, "n_false", l2.lease_epoch).await,
        "FAILED_FALSE"
    );

    // 3. Unknown family STATEMENT_FALSE does NOT corroborate and preserves first_false_family.
    let l3 = claim(&repo, "n_false", "Cal", "unknown", 1040.0).await;
    let out3 = repo
        .report_failure(&failure_req(
            &l3,
            "Cal",
            "unknown",
            "STATEMENT_FALSE",
            true,
            None,
            1050.0,
        ))
        .await
        .unwrap();
    assert_eq!(out3.status, "OPEN");
    assert_eq!(
        node_state(&pool, "n_false").await,
        ("OPEN".into(), 1, None, None, Some("claude".into()), Some(1))
    );
    assert_eq!(
        session_outcome(&pool, "n_false", l3.lease_epoch).await,
        "FAILED_FALSE"
    );

    // 4. Different family (resolved via node.model_family fallback when req sends "unknown")
    //    on the same version corroborates -> NEEDS_REPLAN, clears lease fields, closes FAILED_FALSE.
    let l4 = claim(&repo, "n_false", "Dan", "GPT", 1060.0).await;
    let req4 = failure_req(
        &l4,
        "Dan",
        "unknown",
        "STATEMENT_FALSE",
        true,
        Some("sub-4"),
        1070.0,
    );
    let out4 = repo.report_failure(&req4).await.unwrap();
    assert_eq!(out4.status, "NEEDS_REPLAN");
    assert!(out4.released);
    assert!(!out4.replayed);
    assert_eq!(
        node_state(&pool, "n_false").await,
        (
            "NEEDS_REPLAN".into(),
            1,
            None,
            None,
            Some("claude".into()),
            Some(1),
        )
    );
    assert_eq!(
        session_outcome(&pool, "n_false", l4.lease_epoch).await,
        "FAILED_FALSE"
    );
    let count_before_replay = neg_cache_count(&pool, "n_false").await;
    let replay4 = repo.report_failure(&req4).await.unwrap();
    assert!(replay4.replayed);
    assert_eq!(replay4.status, "NEEDS_REPLAN");
    assert_eq!(replay4.failure_id, out4.failure_id);
    assert_eq!(neg_cache_count(&pool, "n_false").await, count_before_replay);

    // 5. Stale first_false_version != current version starts fresh instead of triggering NEEDS_REPLAN.
    sqlx::query(
        "UPDATE nodes
         SET version = 2, first_false_family = 'claude', first_false_version = 1
         WHERE node_id = 'n_stale'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let ls = claim(&repo, "n_stale", "Eve", "gpt", 1100.0).await;
    let out_stale = repo
        .report_failure(&failure_req(
            &ls,
            "Eve",
            "gpt",
            "STATEMENT_FALSE",
            true,
            None,
            1110.0,
        ))
        .await
        .unwrap();
    assert_eq!(out_stale.status, "OPEN");
    assert_eq!(
        node_state(&pool, "n_stale").await,
        ("OPEN".into(), 2, None, None, Some("gpt".into()), Some(2))
    );
    assert_eq!(
        session_outcome(&pool, "n_stale", ls.lease_epoch).await,
        "FAILED_FALSE"
    );

    // 6. Non-falsification failure classes keep outcome='FAILED' and never touch first_false_* or NEEDS_REPLAN.
    sqlx::query(
        "UPDATE nodes SET first_false_family = 'claude', first_false_version = 1
         WHERE node_id = 'n_nonfalse'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    for (idx, class) in [
        "LOCAL_STUCK",
        "TACTIC_TIMEOUT",
        "HYPOTHESIS_WEAK",
        "MISSING_HYPOTHESIS",
    ]
    .into_iter()
    .enumerate()
    {
        let t = 1200.0 + (idx as f64) * 20.0;
        let ln = claim(&repo, "n_nonfalse", "Fay", "gpt", t).await;
        let out_n = repo
            .report_failure(&failure_req(&ln, "Fay", "gpt", class, true, None, t + 10.0))
            .await
            .unwrap();
        assert_eq!(out_n.status, "OPEN", "{class}");
        assert_eq!(
            node_state(&pool, "n_nonfalse").await,
            ("OPEN".into(), 1, None, None, Some("claude".into()), Some(1)),
            "{class}"
        );
        assert_eq!(
            session_outcome(&pool, "n_nonfalse", ln.lease_epoch).await,
            "FAILED",
            "{class}"
        );
    }

    // 7. release=false keeps LEASED & ACTIVE session, records first_false_family on first claim,
    //    and preserves original first_false_family until a releasing corroborated report arrives.
    let lk1 = claim(&repo, "n_keep", "Gus", "claude", 1300.0).await;
    let out_k1 = repo
        .report_failure(&failure_req(
            &lk1,
            "Gus",
            "claude",
            "STATEMENT_FALSE",
            false,
            None,
            1305.0,
        ))
        .await
        .unwrap();
    assert_eq!(out_k1.status, "LEASED");
    assert!(!out_k1.released);
    let st_k1 = node_state(&pool, "n_keep").await;
    assert_eq!(st_k1.0, "LEASED");
    assert_eq!(st_k1.2.as_deref(), Some("Gus:slot1"));
    assert_eq!(st_k1.4.as_deref(), Some("claude"));
    assert_eq!(st_k1.5, Some(1));
    assert_eq!(
        session_outcome(&pool, "n_keep", lk1.lease_epoch).await,
        "ACTIVE"
    );
    // Releasing by same family still stays OPEN (no self-corroboration).
    let out_k1_rel = repo
        .report_failure(&failure_req(
            &lk1,
            "Gus",
            "claude",
            "STATEMENT_FALSE",
            true,
            None,
            1310.0,
        ))
        .await
        .unwrap();
    assert_eq!(out_k1_rel.status, "OPEN");
    assert_eq!(
        session_outcome(&pool, "n_keep", lk1.lease_epoch).await,
        "FAILED_FALSE"
    );

    // Second family reporting with release=false keeps LEASED and preserves 'claude',
    // then releasing transitions cleanly to NEEDS_REPLAN.
    let lk2 = claim(&repo, "n_keep", "Hana", "gemini", 1320.0).await;
    let out_k2_keep = repo
        .report_failure(&failure_req(
            &lk2,
            "Hana",
            "gemini",
            "STATEMENT_FALSE",
            false,
            None,
            1325.0,
        ))
        .await
        .unwrap();
    assert_eq!(out_k2_keep.status, "LEASED");
    assert_eq!(
        node_state(&pool, "n_keep").await.4.as_deref(),
        Some("claude")
    );
    assert_eq!(
        session_outcome(&pool, "n_keep", lk2.lease_epoch).await,
        "ACTIVE"
    );
    let out_k2_rel = repo
        .report_failure(&failure_req(
            &lk2,
            "Hana",
            "gemini",
            "STATEMENT_FALSE",
            true,
            None,
            1330.0,
        ))
        .await
        .unwrap();
    assert_eq!(out_k2_rel.status, "NEEDS_REPLAN");
    assert_eq!(
        session_outcome(&pool, "n_keep", lk2.lease_epoch).await,
        "FAILED_FALSE"
    );

    check_count_evidence(&pool, &repo).await;
    pool.close().await;
    test_schema::drop(&dsn, &schema).await;
}
