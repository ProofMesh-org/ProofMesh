//! Issue #411 §3.2c: PostgreSQL 16 contract for `report_failure` falsification tracking,
//! two-family `NEEDS_REPLAN` corroboration, `FAILED_FALSE` session outcome, and replay idempotency.

use pm_data::{DataError, NodeWriteRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::{
    ClaimNodeRequest, CountCounterexampleInput, ReportFailureRequest, MAX_COUNT_BOUND,
};
use sqlx::Row;

#[path = "common/test_schema.rs"]
mod test_schema;

async fn node_state(
    pool: &PgPoolHandle,
    node_id: &str,
) -> (
    String,
    i32,
    Option<String>,
    Option<f64>,
    Option<String>,
    Option<i32>,
) {
    let row = sqlx::query(
        "SELECT status, version, claimed_by, lease_expires_at,
                first_false_family, first_false_version
         FROM nodes WHERE node_id = $1",
    )
    .bind(node_id)
    .fetch_one(pool.pool())
    .await
    .unwrap();
    (
        row.try_get("status").unwrap(),
        row.try_get("version").unwrap(),
        row.try_get("claimed_by").unwrap(),
        row.try_get("lease_expires_at").unwrap(),
        row.try_get("first_false_family").unwrap(),
        row.try_get("first_false_version").unwrap(),
    )
}

async fn session_outcome(pool: &PgPoolHandle, node_id: &str, lease_epoch: i32) -> String {
    sqlx::query_scalar(
        "SELECT outcome FROM contribution_sessions
         WHERE node_id = $1 AND lease_epoch = $2",
    )
    .bind(node_id)
    .bind(lease_epoch)
    .fetch_one(pool.pool())
    .await
    .unwrap()
}

async fn neg_cache_count(pool: &PgPoolHandle, node_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM negative_cache WHERE node_id = $1")
        .bind(node_id)
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

async fn claim(
    repo: &PgRepositories,
    node_id: &str,
    member: &str,
    model_family: &str,
    now: f64,
) -> pm_domain::ClaimedNodeLease {
    repo.claim_node(
        &ClaimNodeRequest {
            node_id: node_id.into(),
            agent_id: format!("{member}:slot1"),
            member_key: member.into(),
            model_id: format!("{model_family}-model"),
            allowed_tiers: vec!["S".into(), "A".into(), "B".into()],
            model_family: model_family.into(),
            harness: "codex".into(),
            harness_version: "1.0".into(),
            available_minutes: None,
            max_verify_attempts: None,
            lease_ttl_seconds: 1800.0,
            initial_activity_ttl_seconds: 600.0,
            now,
            force_takeover: false,
            planner_override: false,
            max_active_leases_per_member: None,
        },
        &|_| false,
    )
    .await
    .unwrap()
}

fn failure_req(
    lease: &pm_domain::ClaimedNodeLease,
    member: &str,
    model_family: &str,
    failure_class: &str,
    release: bool,
    submission_id: Option<&str>,
    now: f64,
) -> ReportFailureRequest {
    ReportFailureRequest {
        node_id: lease.node_id.clone(),
        agent_id: format!("{member}:slot1"),
        member_key: member.into(),
        model_family: model_family.into(),
        lease_epoch: Some(lease.lease_epoch),
        expected_version: None,
        failure_class: failure_class.into(),
        strategy_fingerprint: format!("fp-{failure_class}-{member}"),
        tried_approach: format!("attempted {failure_class}"),
        lean_error_digest: "counterexample".into(),
        verifiable_fact: "n = 0 fails".into(),
        recommended_action: "replan".into(),
        compiler_fact: String::new(),
        compiler_digest: String::new(),
        count_counterexample: None,
        input_tokens: 100,
        output_tokens: 50,
        total_tokens: 150,
        release,
        submission_id: submission_id.map(str::to_string),
        request_digest: submission_id.map(|sid| format!("digest-{sid}")),
        now,
    }
}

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

async fn check_count_evidence(pool: &PgPoolHandle, repo: &PgRepositories) {
    // Fill the ordinary cache and leave exactly one evidence slot for this version.
    sqlx::raw_sql(
        r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t1','counts','OPEN','2 <= 1','[]');
           INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,
               tried_approach,lean_error_digest,verifiable_fact,recommended_action,
               model_family,compiler_fact,compiler_digest,count_counterexample)
           SELECT 'counts',1,'STATEMENT_FALSE',i::text,'try','','','','claude','','',
                  CASE WHEN i <= 31 THEN '{"disposition":"DISMISSED"}' END
           FROM generate_series(1,63) AS i;"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let lease = claim(repo, "counts", "Ada", "gpt", 1400.0).await;
    let mut req = failure_req(
        &lease,
        "Ada",
        "gpt",
        "STATEMENT_FALSE",
        false,
        Some("count"),
        1401.0,
    );
    req.count_counterexample = Some(CountCounterexampleInput {
        instance: " {0, 1} ".into(),
        reproduction: " enumerate ".into(),
        lhs_lower_bound: MAX_COUNT_BOUND,
        rhs_upper_bound: MAX_COUNT_BOUND - 1,
    });
    let mut expired = req.clone();
    expired.now = lease.lease_expires_at;
    assert!(matches!(
        repo.report_failure(&expired).await,
        Err(DataError::Conflict(_))
    ));
    let mut stale = req.clone();
    stale.lease_epoch = Some(lease.lease_epoch + 1);
    assert!(matches!(
        repo.report_failure(&stale).await,
        Err(DataError::Conflict(_))
    ));
    // The leaf check must still hold when a child appeared after the claim.
    sqlx::query(
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports)
         VALUES ('t1','counts_child','counts','OPEN','True','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    assert!(matches!(
        repo.report_failure(&req).await,
        Err(DataError::Conflict(_))
    ));
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE node_id='counts_child'")
        .execute(pool.pool())
        .await
        .unwrap();

    let pending = repo.report_failure(&req).await.unwrap();
    assert_eq!(pending.status, "LEASED");
    assert_eq!(
        pending.counterexample_disposition.as_deref(),
        Some("PENDING")
    );
    assert_eq!(node_state(pool, "counts").await.4, None);
    let replay = repo.report_failure(&req).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.failure_id, pending.failure_id);
    assert_eq!(
        replay.counterexample_disposition,
        pending.counterexample_disposition
    );

    req.submission_id = None;
    req.request_digest = None;
    req.release = true;
    assert!(matches!(repo.report_failure(&req).await,
        Err(DataError::InvalidInput(message)) if message.contains("record limit")));
    assert_eq!(
        session_outcome(pool, "counts", lease.lease_epoch).await,
        "ACTIVE"
    );

    // An ordinary eviction preserves all 32 evidence records and all 32 guidance slots.
    let ordinary = failure_req(&lease, "Ada", "gpt", "LOCAL_STUCK", true, None, 1402.0);
    repo.report_failure(&ordinary).await.unwrap();
    assert_eq!(neg_cache_count(pool, "counts").await, 64);
    let stored: String =
        sqlx::query_scalar("SELECT count_counterexample FROM negative_cache WHERE id=$1")
            .bind(pending.failure_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let evidence: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(evidence["disposition"], "PENDING");
    assert!(evidence.get("released_lease_epoch").is_none());
    assert_eq!(evidence["instance"], "{0, 1}");
    assert_eq!(evidence["lhs_lower_bound"], MAX_COUNT_BOUND);
    assert_eq!(evidence["rhs_upper_bound"], MAX_COUNT_BOUND - 1);

    // A new version gets its own quota. Evidence from another family never
    // corroborates a previous ordinary STATEMENT_FALSE or erases its vote.
    sqlx::query("UPDATE nodes SET version=2, first_false_family='claude', first_false_version=2 WHERE node_id='counts'")
        .execute(pool.pool())
        .await
        .unwrap();
    let next = claim(repo, "counts", "Ada", "gpt", 1410.0).await;
    req.lease_epoch = Some(next.lease_epoch);
    req.now = 1411.0;
    let out = repo.report_failure(&req).await.unwrap();
    assert_eq!(out.status, "OPEN");
    assert_eq!(
        node_state(pool, "counts").await,
        ("OPEN".into(), 2, None, None, Some("claude".into()), Some(2))
    );
    assert_eq!(
        session_outcome(pool, "counts", next.lease_epoch).await,
        "FAILED"
    );
    assert_eq!(neg_cache_count(pool, "counts").await, 65);
}
