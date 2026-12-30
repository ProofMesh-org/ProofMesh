use super::*;

// --- #286: the hot read paths must not write ---------------------------------
//
// Every read method owns its transaction (`src/repo/cluster.rs:83-99`,
// `src/repo/tasks.rs:34-69` and `src/repo/nodes/claim.rs:363-378` all start
// `pool.begin_read_only()`), so a caller cannot join that transaction and attempt a
// write inside it. The invariant is asserted the only way left: from the outside.

/// `(table, row count, content digest)` for every ordinary table in this schema.
///
/// The digest covers each row's physical tuple identity (`ctid`) as well as its text,
/// so it also notices an UPDATE that writes back an unchanged value: that still
/// creates a new tuple version even though the row reads the same.
async fn schema_fingerprint(pool: &PgPoolHandle) -> Vec<(String, i64, String)> {
    let mut tx = pool.begin_read_only().await.unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relkind = 'r' ORDER BY c.relname",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    let mut fingerprint = Vec::with_capacity(tables.len());
    for table in tables {
        let row = sqlx::query(&format!(
            "SELECT count(*) AS row_count, \
             coalesce(md5(string_agg(source.ctid::text || ':' || source::text, '|' \
             ORDER BY source.ctid)), '') AS digest \
             FROM \"{table}\" AS source"
        ))
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        fingerprint.push((
            table,
            row.get::<i64, _>("row_count"),
            row.get::<String, _>("digest"),
        ));
    }
    tx.commit().await.unwrap();
    fingerprint
}

/// Call every hot read path against the canonical fixture.
///
/// Any error fails the test, which is the point of the read-only-session case: a read
/// that tried to write would surface as SQLSTATE 25006 (`read_only_sql_transaction`)
/// instead of a value. The value assertions keep the calls from passing vacuously.
async fn read_every_hot_path(repo: &PgRepositories) {
    repo.health_check().await.unwrap();
    assert!(repo.maintenance().await.unwrap().enabled);
    assert_eq!(repo.schedule_policy(100.).await.unwrap().mode, "focus");
    assert_eq!(
        repo.notice_feed(100., &NoticeFeedQuery::default())
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        repo.task_summaries(
            100.,
            &TaskListFilter {
                managed_member: None
            }
        )
        .await
        .unwrap()
        .len(),
        1
    );
    assert_eq!(repo.task_failure_history("t", 100.).await.unwrap().len(), 2);
    let page = repo
        .list_failure_history(
            &ListFailureHistoryQuery {
                task_id: "t".into(),
                limit: 2,
                ..Default::default()
            },
            100.,
        )
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 3); // Two rows and the lookahead.
    assert_eq!(page.failures.len(), 2);
    assert!(repo.get_task("t").await.unwrap().is_some());
    let nodes = repo.list_task_nodes("t", 100.).await.unwrap();
    assert_eq!(nodes.len(), 6);
    let public = repo.live_projection(100., 10., false).await.unwrap();
    let private = repo.live_projection(100., 10., true).await.unwrap();
    assert!(public.task_failures.is_empty());
    assert!(!private.task_failures["t"].is_empty());
    assert_eq!(public.task_nodes, private.task_nodes);
    assert!(private.task_nodes["t"]
        .iter()
        .all(|n| n.statement.is_empty()));
    let mut expected_live_nodes = nodes.clone();
    for node in &mut expected_live_nodes {
        node.statement.clear();
    }
    assert_eq!(private.task_nodes["t"], expected_live_nodes);
    assert_eq!(
        repo.cluster_live_snapshot(100., 10.)
            .await
            .unwrap()
            .totals
            .tasks_merged,
        1
    );
    let open = repo.list_open_nodes("t", 100.).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].node_id, "expired");
    let leases = repo.list_active_leases("Ada", 100.).await.unwrap();
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].node_id, "live");
    assert!(repo
        .get_lease_status("expired", Some("Ada:1"), 100.)
        .await
        .unwrap()
        .is_some());
    assert!(repo.member_token("token", 100.).await.unwrap().is_some());
    assert!(repo.get_task_scope("t").await.unwrap().is_some());
    assert_eq!(
        repo.get_task_overview_bundle("t", 100.)
            .await
            .unwrap()
            .unwrap()
            .nodes
            .len(),
        6
    );
}

pub(super) async fn hot_reads_write_nothing(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    seed(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    let baseline = schema_fingerprint(&pool).await;
    read_every_hot_path(&repo).await;
    let after_reads = schema_fingerprint(&pool).await;
    assert_eq!(
        baseline, after_reads,
        "a hot read path wrote to the database (fingerprint changed)"
    );

    // Positive control: the fingerprint has to notice a write, or the assertion above
    // is meaningless. `nodes` triggers are not involved: the probe is its own table.
    let mut control = pool.begin_read_write().await.unwrap();
    sqlx::query("CREATE TABLE pm_hot_read_probe(value INTEGER)")
        .execute(&mut *control)
        .await
        .unwrap();
    sqlx::query("INSERT INTO pm_hot_read_probe(value) VALUES(1)")
        .execute(&mut *control)
        .await
        .unwrap();
    control.commit().await.unwrap();
    assert_ne!(
        baseline,
        schema_fingerprint(&pool).await,
        "the fingerprint missed an INSERT, so it cannot prove an absence of writes"
    );
    let mut cleanup = pool.begin_read_write().await.unwrap();
    sqlx::query("DROP TABLE pm_hot_read_probe")
        .execute(&mut *cleanup)
        .await
        .unwrap();
    cleanup.commit().await.unwrap();
    assert_eq!(
        baseline,
        schema_fingerprint(&pool).await,
        "restoring the fixture did not return the schema to its baseline"
    );
    pool.close().await;
}

pub(super) async fn hot_reads_survive_read_only_session(config: PgPoolConfig) {
    let writable = PgPoolHandle::connect(&config).await.unwrap();
    seed(&writable).await;
    sqlx::query("CREATE TABLE pm_read_only_probe(value INTEGER)")
        .execute(writable.pool())
        .await
        .unwrap();

    let separator = if config.dsn.contains('?') { '&' } else { '?' };
    let read_only = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 1,
        ..PgPoolConfig::new(format!(
            "{}{separator}options[default_transaction_read_only]=on",
            config.dsn
        ))
        .with_schema(config.schema.clone().unwrap())
    })
    .await
    .unwrap();

    // Control: the same session refuses a write, so a read that wrote cannot pass.
    let mut refused = read_only.begin_read_write().await.unwrap();
    let error = sqlx::query("INSERT INTO pm_read_only_probe(value) VALUES(0)")
        .execute(&mut *refused)
        .await
        .expect_err("a read-only session accepted an INSERT");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    refused.rollback().await.unwrap();

    read_every_hot_path(&PgRepositories::new(read_only.clone())).await;

    // ... and no hot read path reset the session mode behind our back.
    let mut still_read_only = read_only.begin_read_write().await.unwrap();
    let error = sqlx::query("UPDATE pm_read_only_probe SET value = value")
        .execute(&mut *still_read_only)
        .await
        .expect_err("a hot read path made the session writable again");
    assert_eq!(
        error.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    still_read_only.rollback().await.unwrap();

    // The fixture itself is writable, so the refusals above are the session mode and
    // not a role without table privileges.
    sqlx::query("INSERT INTO pm_read_only_probe(value) VALUES(1)")
        .execute(writable.pool())
        .await
        .unwrap();
    writable.close().await;
    read_only.close().await;
}
