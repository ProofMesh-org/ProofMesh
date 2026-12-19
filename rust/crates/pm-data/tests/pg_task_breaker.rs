//! #726 slice 3: PG16 contract for the task breaker: false-count trip
//! threshold, LOCAL_STUCK as a non-tripping secondary signal, alert dedup
//! against the snapshot trip state, lease-backlog flagging, the optional
//! auto-pause action (Goldbach gap tasks only, idempotent), and the live
//! paused-population view on the repository read boundary.

use pm_data::{
    task_breaker::{apply_catalogue_pause_tag, run_task_breaker_pass, TaskBreakerRepository},
    DataError, PgPoolConfig, PgPoolHandle, PgRepositories, PlannerWriteRepository,
};
use pm_domain::{PlannerActor, UpdateTaskPolicyDbParams, CATALOGUE_PAUSE_TAG};
use std::time::Duration;

fn test_dsn() -> Option<String> {
    let required = std::env::var("PROOFMESH_REQUIRE_PG_TEST").ok().as_deref() == Some("1");
    match std::env::var("PROOFMESH_DATABASE_URL") {
        Ok(dsn) if !dsn.trim().is_empty() => Some(dsn),
        _ if required => {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL to be set")
        }
        _ => None,
    }
}

async fn seed_failures(pool: &PgPoolHandle, node_id: &str, class: &str, times: usize) {
    for _ in 0..times {
        sqlx::query(
            "INSERT INTO negative_cache(
                 node_id, version, failure_class, strategy_fingerprint, tried_approach,
                 lean_error_digest, verifiable_fact, recommended_action, model_family,
                 compiler_fact, compiler_digest)
             VALUES($1, (SELECT version FROM nodes WHERE node_id=$1), $2, 'fp', '', '', '', '', 'm', '', '')",
        )
        .bind(node_id)
        .bind(class)
        .execute(pool.pool())
        .await
        .unwrap();
    }
}

async fn setup() -> Option<(PgPoolHandle, PgPoolHandle, String)> {
    let dsn = test_dsn()?;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    // Parallel fixtures can observe the same clock tick. Only tear down a
    // schema we created exclusively, never reuse another fixture's schema.
    let schema: String =
        sqlx::query_scalar("SELECT 'pm_breaker_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(admin.pool())
            .await
            .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_secs(10)),
        ..PgPoolConfig::new(&dsn).with_schema(&schema)
    })
    .await
    .expect("connect test schema");
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();

    Some((pool, admin, schema))
}

async fn teardown(pool: PgPoolHandle, admin: PgPoolHandle, schema: String) {
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn parallel_breaker_fixtures_survive_independent_teardown() {
    let (first, second) = tokio::join!(setup(), setup());
    let (Some((pool, admin, schema)), Some((other, owner, name))) = (first, second) else {
        return;
    };
    assert_ne!(schema, name);
    teardown(other, owner, name).await;
    let (active, nodes): (String, i64) =
        sqlx::query_as("SELECT current_schema()::text, count(*) FROM nodes")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    assert_eq!(active, schema);
    assert_eq!(nodes, 0);
    teardown(pool, admin, schema).await;
}

#[tokio::test]
async fn postgres_task_breaker_contract() {
    let Some((pool, admin, schema)) = setup().await else {
        return;
    };
    // L-breaker-a: 10 STATEMENT_FALSE -> trips at the default threshold.
    // L-breaker-b: 20 LOCAL_STUCK -> secondary signal only, never trips.
    // L-breaker-c: 3 STATEMENT_FALSE, already catalogue-paused -> no trip.
    // L-breaker-d: clean -> nothing.
    // L-breaker-e: 12 STATEMENT_FALSE + 6 active leases -> trips + backlog.
    // LOCAL-x:   10 STATEMENT_FALSE, not a Goldbach gap id -> trips, but
    //              auto-pause must skip it (domain rule).
    for (task_id, status, tags) in [
        ("L-breaker-a", "ACTIVE", "[]"),
        ("L-breaker-b", "ACTIVE", "[]"),
        ("L-breaker-c", "ACTIVE", r#"["goldbach:catalogue-paused"]"#),
        ("L-breaker-d", "ACTIVE", "[]"),
        ("L-breaker-e", "ACTIVE", "[]"),
        ("LOCAL-x", "ACTIVE", "[]"),
    ] {
        sqlx::query(
            "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,tags)
             VALUES($1,'M','stmt','[]','lean',$2,$3)",
        )
        .bind(task_id)
        .bind(status)
        .bind(tags)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    for (node_id, task_id, status) in [
        ("n-a1", "L-breaker-a", "OPEN"),
        ("n-a2", "L-breaker-a", "OPEN"),
        ("n-b1", "L-breaker-b", "OPEN"),
        ("n-b2", "L-breaker-b", "OPEN"),
        ("n-c1", "L-breaker-c", "VERIFIED"),
        ("n-d1", "L-breaker-d", "OPEN"),
        ("n-e1", "L-breaker-e", "VERIFIED"),
        ("n-x1", "LOCAL-x", "OPEN"),
    ] {
        sqlx::query(
            "INSERT INTO nodes(node_id,task_id,statement,imports,status)
             VALUES($1,$2,'stmt','[]',$3)",
        )
        .bind(node_id)
        .bind(task_id)
        .bind(status)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    // Six active leases on L-breaker-e, all expiring after every test time.
    for idx in 0..6 {
        sqlx::query(
            "INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_expires_at)
             VALUES($1,'L-breaker-e','stmt','[]','LEASED',$2)",
        )
        .bind(format!("n-e-lease-{idx}"))
        .bind(1_700_001_000_f64)
        .execute(pool.pool())
        .await
        .unwrap();
    }
    seed_failures(&pool, "n-a1", "STATEMENT_FALSE", 5).await;
    seed_failures(&pool, "n-a2", "STATEMENT_FALSE", 5).await;
    seed_failures(&pool, "n-b1", "LOCAL_STUCK", 10).await;
    seed_failures(&pool, "n-b2", "LOCAL_STUCK", 10).await;
    seed_failures(&pool, "n-c1", "STATEMENT_FALSE", 3).await;
    seed_failures(&pool, "n-e1", "STATEMENT_FALSE", 12).await;
    seed_failures(&pool, "n-x1", "STATEMENT_FALSE", 10).await;

    let t0 = 1_700_000_000.;
    // First pass: trips alert immediately (no grace period needed — the
    // failures are historical), auto-pause off.
    let outcome = run_task_breaker_pass(&pool, t0, 10, 5, false)
        .await
        .unwrap();
    let ids: Vec<&str> = outcome
        .snapshot
        .records
        .iter()
        .map(|r| r.task_id.as_str())
        .collect();
    assert_eq!(ids, vec!["L-breaker-a", "L-breaker-e", "LOCAL-x"]);
    let rec_a = &outcome.snapshot.records[0];
    assert_eq!(rec_a.false_count, 10);
    assert_eq!(rec_a.stuck_count, 0);
    assert!(!rec_a.lease_backlog);
    assert_eq!(rec_a.recommended_action, "planner-audit");
    let rec_e = &outcome.snapshot.records[1];
    assert_eq!(rec_e.false_count, 12);
    assert_eq!(rec_e.active_leases, 6);
    assert!(rec_e.lease_backlog);
    // L-breaker-b's 20 LOCAL_STUCK never trip: not in records, not tripped.
    assert!(!outcome.snapshot.trip_state.contains_key("L-breaker-b"));
    assert_eq!(outcome.alerts, ids);
    assert!(outcome.paused_now.is_empty());
    assert_eq!(outcome.snapshot.trip_state["L-breaker-a"].tripped_at, t0);

    // Repository read-back: snapshot plus the live paused population.
    let repo = PgRepositories::new(pool.clone());
    let payload = repo.task_breaker(t0 + 10.).await.unwrap();
    assert_eq!(payload["records"].as_array().unwrap().len(), 3);
    let population = &payload["paused_population"];
    assert_eq!(population["active_total"], 6);
    assert_eq!(population["paused_total"], 1);
    assert_eq!(population["truly_running_total"], 5);
    assert_eq!(population["paused_task_ids"][0], "L-breaker-c");
    assert_eq!(payload["scanned_age_seconds"].as_f64(), Some(10.));

    // Second pass, no new failures: still tripped, but dedup silences the
    // alert and the first-trip stamp carries.
    let outcome = run_task_breaker_pass(&pool, t0 + 100., 10, 5, false)
        .await
        .unwrap();
    assert!(outcome.alerts.is_empty());
    assert_eq!(outcome.snapshot.records.len(), 3);
    assert_eq!(outcome.snapshot.trip_state["L-breaker-a"].tripped_at, t0);
    assert!(!outcome.snapshot.trip_state["L-breaker-a"].paused_by_breaker);

    // L-breaker-a grows to 12 failures; auto-pause on: only the grown task
    // re-alerts, and both paused-eligible tripped tasks get the tag while
    // the non-gap LOCAL-x is skipped.
    seed_failures(&pool, "n-a1", "STATEMENT_FALSE", 2).await;
    let outcome = run_task_breaker_pass(&pool, t0 + 200., 10, 5, true)
        .await
        .unwrap();
    assert_eq!(outcome.alerts, vec!["L-breaker-a".to_string()]);
    assert_eq!(
        outcome.paused_now,
        vec!["L-breaker-a".to_string(), "L-breaker-e".to_string()]
    );
    let state_a = &outcome.snapshot.trip_state["L-breaker-a"];
    assert_eq!(state_a.false_count_at_trip, 12);
    assert_eq!(state_a.tripped_at, t0);
    assert!(state_a.paused_by_breaker);
    for task_id in ["L-breaker-a", "L-breaker-e"] {
        let tags: String = sqlx::query_scalar("SELECT tags FROM tasks WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(pool.pool())
            .await
            .unwrap();
        assert!(
            tags.contains("goldbach:catalogue-paused"),
            "{task_id} must carry the pause tag, got {tags}"
        );
    }
    let local_tags: String = sqlx::query_scalar("SELECT tags FROM tasks WHERE task_id='LOCAL-x'")
        .fetch_one(pool.pool())
        .await
        .unwrap();
    assert_eq!(
        local_tags, "[]",
        "non-gap task must not receive the pause tag"
    );

    // Fourth pass: auto-pause is idempotent (already tagged) and the counts
    // are unchanged (no re-alert).
    let outcome = run_task_breaker_pass(&pool, t0 + 300., 10, 5, true)
        .await
        .unwrap();
    assert!(outcome.alerts.is_empty());
    assert!(outcome.paused_now.is_empty());

    // The snapshot persists in runtime_settings.
    let row: String =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name='task_breaker_snapshot'")
            .fetch_one(pool.pool())
            .await
            .unwrap();
    let doc: serde_json::Value = serde_json::from_str(&row).unwrap();
    assert_eq!(doc["records"].as_array().unwrap().len(), 3);
    assert!(doc["trip_state"]["L-breaker-e"]["paused_by_breaker"].is_boolean());

    teardown(pool, admin, schema).await;
}

async fn seed_gap(pool: &PgPoolHandle, tags: &str) {
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,tags)
         VALUES('L-reset','M','stmt','[]','lean',$1)",
    )
    .bind(tags)
    .execute(pool.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO nodes(node_id,task_id,statement,imports)
         VALUES('root','L-reset','stmt','[]'), ('other','L-reset','stmt','[]')",
    )
    .execute(pool.pool())
    .await
    .unwrap();
}

async fn gap_tags(pool: &PgPoolHandle) -> String {
    sqlx::query_scalar("SELECT tags FROM tasks WHERE task_id='L-reset'")
        .fetch_one(pool.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn replan_and_resume_require_fresh_failures_even_after_eviction() {
    let Some((pool, admin, schema)) = setup().await else {
        return;
    };
    seed_gap(&pool, r#"["keep"]"#).await;
    seed_failures(&pool, "root", "STATEMENT_FALSE", 2).await;
    seed_failures(&pool, "other", "STATEMENT_FALSE", 2).await;
    let trip = run_task_breaker_pass(&pool, 100., 2, 5, true)
        .await
        .unwrap();
    assert_eq!(trip.paused_now, ["L-reset"]);
    let repo = PgRepositories::new(pool.clone());
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("Planner".into()),
    };
    repo.replan_node(&actor, &serde_json::json!({"node_id":"root"}), 105.)
        .await
        .unwrap();
    // Existing leases can still report while the catalogue is paused.
    seed_failures(&pool, "other", "STATEMENT_FALSE", 2).await;
    let resumed = repo
        .update_task_policy(&UpdateTaskPolicyDbParams {
            actor,
            task_id: "L-reset".into(),
            catalogue_paused: Some(false),
            priority: None,
            tags: None,
            expected_tags: None,
            co_planners: None,
            dispatch_enabled: None,
            owner_planner: None,
        })
        .await
        .unwrap();
    assert_eq!(resumed.tags, ["keep"]);

    // Simulate a stale replica and the next normal pass. Losing the alert
    // snapshot must not lose the acknowledgement.
    sqlx::query("DELETE FROM runtime_settings WHERE name='task_breaker_snapshot'")
        .execute(pool.pool())
        .await
        .unwrap();
    let unchanged = run_task_breaker_pass(&pool, 400., 2, 5, true)
        .await
        .unwrap();
    assert!(unchanged.paused_now.is_empty() && unchanged.alerts.is_empty());
    assert!(unchanged.snapshot.records.is_empty());
    assert_eq!(gap_tags(&pool).await, r#"["keep"]"#);

    sqlx::query("DELETE FROM negative_cache WHERE node_id='other'")
        .execute(pool.pool())
        .await
        .unwrap();
    seed_failures(&pool, "root", "STATEMENT_FALSE", 1).await;
    assert!(run_task_breaker_pass(&pool, 700., 2, 5, true)
        .await
        .unwrap()
        .paused_now
        .is_empty());
    seed_failures(&pool, "root", "STATEMENT_FALSE", 1).await;
    let retrip = run_task_breaker_pass(&pool, 1000., 2, 5, true)
        .await
        .unwrap();
    assert_eq!(retrip.alerts, ["L-reset"]);
    assert_eq!(retrip.paused_now, ["L-reset"]);
    assert_eq!(retrip.snapshot.records[0].false_count, 2);
    assert!(gap_tags(&pool).await.contains(CATALOGUE_PAUSE_TAG));

    // A tag-only resume also acknowledges the pause even if the snapshot is stale.
    sqlx::query("UPDATE tasks SET tags='[]' WHERE task_id='L-reset'")
        .execute(pool.pool())
        .await
        .unwrap();
    let next = run_task_breaker_pass(&pool, 1300., 2, 5, true)
        .await
        .unwrap();
    assert!(next.paused_now.is_empty() && next.snapshot.records.is_empty());
    assert_eq!(gap_tags(&pool).await, "[]");
    teardown(pool, admin, schema).await;
}

#[tokio::test]
async fn obsolete_versions_and_pruned_nodes_cannot_pause_a_gap() {
    let Some((pool, admin, schema)) = setup().await else {
        return;
    };
    seed_gap(&pool, "[]").await;
    for node in ["root", "other"] {
        seed_failures(&pool, node, "STATEMENT_FALSE", 5).await;
    }
    sqlx::query("UPDATE nodes SET version=2 WHERE node_id='root'")
        .execute(pool.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET status='PRUNED' WHERE node_id='other'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(!apply_catalogue_pause_tag(&pool, "L-reset").await.unwrap());
    let pass = run_task_breaker_pass(&pool, 100., 1, 5, true)
        .await
        .unwrap();
    assert!(pass.snapshot.records.is_empty());
    assert_eq!(gap_tags(&pool).await, "[]");
    teardown(pool, admin, schema).await;
}

#[tokio::test]
async fn malformed_catalogue_tags_are_preserved_byte_for_byte() {
    let Some((pool, admin, schema)) = setup().await else {
        return;
    };
    let malformed = r#"["keep",broken"#;
    seed_gap(&pool, malformed).await;
    seed_failures(&pool, "root", "STATEMENT_FALSE", 10).await;
    assert!(matches!(
        apply_catalogue_pause_tag(&pool, "L-reset").await,
        Err(DataError::Decode(_))
    ));
    assert!(matches!(
        run_task_breaker_pass(&pool, 100., 10, 5, true).await,
        Err(DataError::Decode(_))
    ));
    assert_eq!(gap_tags(&pool).await, malformed);
    teardown(pool, admin, schema).await;
}
