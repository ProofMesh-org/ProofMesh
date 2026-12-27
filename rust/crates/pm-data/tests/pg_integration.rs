//! Set PROOFMESH_DATABASE_URL to run against a disposable schema on PostgreSQL 16.
#[path = "common/bootstrap.rs"]
mod bootstrap;
mod common;
#[path = "common/live_snapshot.rs"]
mod live_snapshot;
use pm_data::{
    AuthRepository, ClusterRepository, DataError, McpReadRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, TaskRepository,
};
use pm_domain::{ListFailureHistoryQuery, NoticeFeedQuery, TaskListFilter};
use sqlx::Row;
use std::{
    env,
    time::{Duration, Instant},
};

#[path = "common/test_schema.rs"]
mod test_schema;

async fn seed(pool: &PgPoolHandle) {
    let mut tx = pool.begin_read_write().await.unwrap();
    for statement in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source)
            VALUES ('t','Demo','True','["Mathlib"]','lean','owner','["co"]','["demo"]','merged')"#,
        "INSERT INTO nodes(task_id,node_id,status,statement,imports) VALUES ('t','root','VERIFIED','True','[]')",
        r#"INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,depends_on,lease_expires_at,
            lease_epoch,claimed_by,model_id,harness,dispatch_paused)
            VALUES ('t','expired','root','LEASED','True','[]','["root"]',100,1,'Ada:1','model','cli',0),
            ('t','live','root','LEASED','True','[]','[]',101,2,'Ada:1','model','cli',0),
            ('t','done','root','VERIFIED','True','[]','[]',NULL,0,NULL,'model','cli',0),
            ('t','paused','root','NEEDS_REPLAN','True','[]','[]',NULL,0,NULL,'model','cli',1),
            ('t','pruned','root','PRUNED','True','[]','[]',NULL,0,NULL,'model','cli',0)"#,
        "INSERT INTO negative_cache(id,node_id,version,failure_class,strategy_fingerprint,tried_approach,lean_error_digest,verifiable_fact,recommended_action,model_family,compiler_fact,compiler_digest)
         SELECT id,node_id,version,class,'','','','','','','',''
         FROM (VALUES (1,'expired',1,'LOCAL_STUCK'), (2,'expired',1,'MISSING_LEMMA'),
              (3,'expired',1,'LOCAL_STUCK'), (4,'expired',0,'STALE'),
              (5,'done',1,'CLOSED'), (6,'live',1,'BUSY')) AS f(id,node_id,version,class)",
        "INSERT INTO host_maintenance(singleton,enabled,updated_at) VALUES (1,1,65)
            ON CONFLICT(singleton) DO UPDATE SET enabled=1,updated_at=65",
        r#"INSERT INTO member_presence(member_key,role,roles,harness,model_id,last_seen_at,last_action)
            VALUES ('Ada','prover','["prover"]','cli','model',90,'heartbeat'),('old','prover','[]','cli','model',89,'old')"#,
        "INSERT INTO verifications(node_id,lease_epoch,tier,backend,ok,guard_ok,duration_ms,peak_rss_mb,lean_error_digest,verifiable_fact,compiler_checked)
            VALUES ('done',2,'L1','lean',1,1,41,128.5,'ok','verified',1)",
        "INSERT INTO contribution_sessions(task_id,node_id,lease_epoch,agent_id,member_key,model_id,harness,started_at,last_activity_at,ended_at,active_seconds,reported_total_tokens,outcome)
            VALUES ('t','done',2,'Ada:1','Ada','model','cli',82,88,88,6,1500,'VERIFIED'),
                   ('t','live',2,'Ada:1','Ada','model','cli',89,92,NULL,3,0,'ACTIVE')",
        "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,status,child_specs,glue_proof,rationale,target_version,created_at)
            VALUES ('prop1','t','root','Ada','PENDING','[]','trivial','split',1,85)",
        "INSERT INTO global_notices(id,publisher,request_key,audience,body,level,public,action,created_at,starts_at,expires_at,revoked_at,task_id,deadline)
            VALUES (1,'host','one','human','hello','info',1,'inform',80,90,NULL,NULL,NULL,NULL),
                   (2,'host','two','human','private','info',0,'inform',80,90,NULL,NULL,NULL,NULL),
                   (3,'host','three','human','expired','info',1,'inform',80,90,100,NULL,NULL,NULL),
                   (4,'host','four','human','revoked','info',1,'inform',80,90,NULL,95,NULL,NULL),
                   (5,'host','five','human','future','info',1,'inform',80,101,NULL,NULL,NULL,NULL),
                   (7,'host','seven','agent','focus','info',0,'focus',80,95,110,NULL,'t',105),
                   (8,'host','eight','agent','planned','info',0,'pause',80,115,130,NULL,NULL,120)",
        "INSERT INTO global_receipts(notice_id,member,delivered_at,acknowledged_at)
            VALUES (1,'Ada',90,91)",
        r#"INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,roles,created_at,last_used_at,revoked_at)
            VALUES ('id','token','hint','Ada','prover','["prover"]',50,60,NULL),
                   ('old','revoked','hint','Ada','prover','["prover"]',50,60,90)"#,
        r#"INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
            VALUES (42,'ada-gh','Ada','["prover"]',40)"#,
        "INSERT INTO github_sessions(session_hash,github_id,login,expires_at) VALUES ('session',42,'session-login',101)",
        "INSERT INTO prover_instances(member_id,slot,agent_id,enabled,session_hash,issuer_hash,last_seen_at)
            VALUES ('Ada',1,'Ada:1',1,'instance','device',90),('Ada',2,'Ada:2',0,'disabled','device',89)"
    ] {sqlx::query(statement).execute(&mut *tx).await.unwrap();}
    tx.commit().await.unwrap();
}

async fn node_detail_and_guidance(pool: &PgPoolHandle, repo: &PgRepositories) {
    use pm_data::PlannerWriteRepository;
    use pm_domain::{DomainError, GuidanceBaseline, PlannerActor};
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE nodes SET verified_body='by trivial', verified_helpers='lemma h : True := by trivial', draft_checkpoint='private' WHERE node_id IN ('done','paused')")
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    assert!(repo.node_detail("wrong", "done").await.unwrap().is_none());
    let solved = repo.node_detail("t", "done").await.unwrap().unwrap();
    assert_eq!(solved.verified_body.as_deref(), Some("by trivial"));
    assert_eq!(
        solved.verified_helpers.as_deref(),
        Some("lemma h : True := by trivial")
    );
    let paused = repo.node_detail("t", "paused").await.unwrap().unwrap();
    assert!(paused.verified_body.is_none() && paused.verified_helpers.is_none());
    let base = GuidanceBaseline {
        version: paused.version,
        planner_guidance: paused.planner_guidance,
    };
    let actor = PlannerActor {
        role: "planner".into(),
        member_id: Some("owner".into()),
    };
    repo.set_node_guidance(&actor, "paused", "first", Some(&base))
        .await
        .unwrap();
    assert!(matches!(
        repo.set_node_guidance(&actor, "paused", "stale", Some(&base))
            .await,
        Err(DomainError::Conflict(_))
    ));
    let latest = repo.node_detail("t", "paused").await.unwrap().unwrap();
    assert_eq!(latest.planner_guidance, "first");
    let old_version = GuidanceBaseline {
        version: latest.version - 1,
        planner_guidance: latest.planner_guidance,
    };
    assert!(matches!(
        repo.set_node_guidance(&actor, "paused", "", Some(&old_version))
            .await,
        Err(DomainError::Conflict(_))
    ));
}

async fn check_overview_fragment_bytes(pool: &PgPoolHandle, repo: &PgRepositories) {
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('capacity','Capacity','True','[]','lean')",
        "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,
                           verified_body,verified_helpers,glue_proof,glue_helpers)
         VALUES ('capacity','cap-root',NULL,'DECOMPOSED','True','[]','old','old','∀','α'),
                ('capacity','cap-child','cap-root','VERIFIED','True','[]','λ','β','old','old'),
                ('capacity','cap-old','cap-root','PRUNED','True','[]','old','old','old','old')",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let sizes = |bundle: pm_domain::TaskOverviewBundle| {
        bundle
            .nodes
            .iter()
            .map(|n| n.assembly_fragment_bytes)
            .collect::<Vec<_>>()
    };
    let before = repo
        .get_task_overview_bundle("capacity", 100.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sizes(before), [5, 4, 0]);
    sqlx::query("UPDATE nodes SET version=version+1, status='OPEN' WHERE node_id='cap-child'")
        .execute(pool.pool())
        .await
        .unwrap();
    let after = repo
        .get_task_overview_bundle("capacity", 101.)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sizes(after), [5, 0, 0]);
}

async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pool.health_check().await.unwrap();
    let mut tx = pool.begin_read_only().await.unwrap();
    let settings = sqlx::query(
        "SELECT current_schema()::text AS schema_name, setting FROM pg_settings WHERE name=$1",
    )
    .bind("statement_timeout")
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        settings.get::<String, _>("schema_name"),
        config.schema.as_deref().unwrap()
    );
    assert_eq!(settings.get::<String, _>("setting"), "5000");
    tx.commit().await.unwrap();
    seed(&pool).await;
    let repo = PgRepositories::new(pool.clone());
    common::check(&repo).await;
    node_detail_and_guidance(&pool, &repo).await;
    let open = repo.list_open_nodes("t", 100.).await.unwrap();
    assert_eq!(open[0].node_id, "expired");
    assert!(!open[0].has_checkpoint);
    for draft in [
        "by trivial",
        r#"{"note":"handoff","partial_code":"","helpers":""}"#,
    ] {
        sqlx::query("UPDATE nodes SET draft_checkpoint=$1 WHERE node_id='expired'")
            .bind(draft)
            .execute(pool.pool())
            .await
            .unwrap();
        let listed = repo.list_open_nodes("t", 100.).await.unwrap();
        let entry = serde_json::to_value(&listed[0]).unwrap();
        assert_eq!(entry["has_checkpoint"], true);
        assert!(entry.get("draft_checkpoint").is_none());
    }
    let tasks = repo.dispatch_tasks("lean").await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].task_id, "t");
    let batch = repo
        .dispatch_read_batch(&["t".into()], 100., true, true)
        .await
        .unwrap();
    let nodes = &batch.nodes["t"];
    assert_eq!(nodes.len(), 5);
    assert_eq!(
        nodes
            .iter()
            .find(|n| n.node_id == "expired")
            .unwrap()
            .status,
        "OPEN"
    );
    assert_eq!(
        nodes.iter().find(|n| n.node_id == "live").unwrap().status,
        "LEASED"
    );
    assert!(batch.cache_families.is_empty());
    assert!(batch.holes.is_empty());
    check_note_pages(&pool, &repo).await;
    live_snapshot::consistent_across_write(&pool).await;

    // Legacy reads must still complete when projection-only tables are unavailable.
    let mut projection_lock = pool.begin_read_write().await.unwrap();
    sqlx::query("LOCK TABLE negative_cache IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *projection_lock)
        .await
        .unwrap();
    let legacy = repo.cluster_live_snapshot(100., 10.).await.unwrap();
    projection_lock.rollback().await.unwrap();
    assert_eq!(legacy.tasks.len(), 1);
    assert_eq!(legacy.usage.proof_tokens, 1500);
    assert_eq!(legacy.contributions, Default::default());
    assert!(legacy.recent_notes.is_empty());
    assert!(legacy.task_nodes.is_empty());
    assert!(legacy.task_failures.is_empty());

    // NUMERIC preserves the scale of an imported whole value, even in SUM.
    sqlx::query(
        "UPDATE contribution_sessions
         SET reported_total_tokens = 340282366920938463463374607431768211455.00,
             reported_input_tokens = 8.00, reported_output_tokens = 0.000
         WHERE node_id = 'done'",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let scaled = repo.live_projection(100., 10., true).await.unwrap();
    assert_eq!(scaled.usage.proof_tokens, u128::MAX);
    assert_eq!(scaled.usage.input_tokens, 8);
    assert_eq!(scaled.usage.output_tokens, 0);
    assert_eq!(
        scaled.recent_completions[0].reported_total_tokens,
        u128::MAX
    );
    assert_eq!(
        scaled.contributions.sessions[0].reported_total_tokens,
        u128::MAX
    );

    for invalid in [
        "0.01",
        "-1.00",
        "340282366920938463463374607431768211456.00",
    ] {
        sqlx::query(
            "UPDATE contribution_sessions SET reported_total_tokens = $1::text::numeric
             WHERE node_id = 'done'",
        )
        .bind(invalid)
        .execute(pool.pool())
        .await
        .unwrap();
        assert!(matches!(
            repo.cluster_live_snapshot(100., 10.).await,
            Err(DataError::Decode(_))
        ));
    }

    let mut tx = pool.begin_read_only().await.unwrap();
    let stored: String = sqlx::query("SELECT status FROM nodes WHERE node_id=$1")
        .bind("expired")
        .fetch_one(&mut *tx)
        .await
        .unwrap()
        .get("status");
    assert_eq!(stored, "LEASED");
    let e = sqlx::query("UPDATE nodes SET status='OPEN' WHERE node_id=$1")
        .bind("expired")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("25006")
    );
    tx.rollback().await.unwrap();

    let mut tx = pool.begin_read_only().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout = '10ms'")
        .execute(&mut *tx)
        .await
        .unwrap();
    let e = sqlx::query("SELECT pg_sleep(0.2)")
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("57014")
    );
    assert!(matches!(DataError::from(e), DataError::Unavailable(_)));
    tx.rollback().await.unwrap();

    let mut tx = pool.begin_read_write().await.unwrap();
    let e = sqlx::query("INSERT INTO host_maintenance(singleton) VALUES ($1)")
        .bind(1)
        .execute(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        e.as_database_error().unwrap().code().as_deref(),
        Some("23505")
    );
    assert!(matches!(DataError::from(e), DataError::Conflict(_)));
    tx.rollback().await.unwrap();

    check_summary_activity(&pool, &repo).await;
    let mut tx = pool.begin_read_write().await.unwrap();
    sqlx::query("UPDATE tasks SET imports=$1 WHERE task_id=$2")
        .bind("bad json")
        .bind("t")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        repo.get_task("t").await,
        Err(DataError::Decode(_))
    ));
    check_failure_pages(&pool, &repo).await;
    check_overview_fragment_bytes(&pool, &repo).await;
    pool.close().await;

    // Opening the connection shares the 100 ms acquire budget, which a loaded host can exceed.
    // Connect lazily and retry until the only connection is held; only the next acquire must time out.
    let limited = PgPoolHandle::connect_lazy(&PgPoolConfig {
        max_connections: 1,
        acquire_timeout: Duration::from_millis(100),
        ..config
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let held = loop {
        match limited.pool().acquire().await {
            Ok(conn) => break conn,
            Err(sqlx::Error::PoolTimedOut) if Instant::now() < deadline => {}
            Err(e) => panic!("acquire the pool's only connection: {e}"),
        }
    };
    assert!(matches!(
        limited.begin_read_only().await,
        Err(DataError::PoolTimeout(_))
    ));
    drop(held);
    limited.close().await;
}
#[tokio::test]
async fn postgres_read_contract() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping PostgreSQL contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_data").await;
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let schema_name = config.schema.clone().unwrap();
            exercise(config).await;
            eprintln!("Verified PostgreSQL 16 contract against schema {schema_name}");
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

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

/// #286: calling the hot read paths leaves the schema byte-for-byte unchanged.
///
/// Fingerprint every table, call every hot read, fingerprint again, and require the
/// two snapshots to be identical. A committed write that changed no row count (an
/// UPDATE keeping the same text) would still move the content digest, and a positive
/// control right after the comparison proves the fingerprint actually notices writes,
/// so the no-write assertion cannot pass by measuring nothing.
#[tokio::test]
async fn postgres_hot_read_paths_write_nothing() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping PostgreSQL hot-read contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_hot_read").await;
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let schema_name = config.schema.clone().unwrap();
            hot_reads_write_nothing(config).await;
            eprintln!("Verified no-write hot read contract against schema {schema_name}");
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn hot_reads_write_nothing(config: PgPoolConfig) {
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

/// #286: every hot read still succeeds under a session that refuses writes.
///
/// `src/pool.rs:105` opens each hot read transaction as `REPEATABLE READ READ ONLY`.
/// Forcing the session default (`default_transaction_read_only=on`, sqlx sends it as a
/// startup option) puts the same floor under *every* statement the repositories can
/// issue, so a read that tried to INSERT, UPDATE or DELETE would come back as SQLSTATE
/// 25006 instead of a value. The control assertions keep this honest in both
/// directions: a write must be refused, and the same fixture must stay writable from a
/// normal pool, which rules out a missing privilege as the cause of the refusal.
#[tokio::test]
async fn postgres_hot_read_paths_survive_a_read_only_session() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!("Skipping PostgreSQL hot-read contract (PROOFMESH_DATABASE_URL unset)");
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_hot_ro").await;
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let schema_name = config.schema.clone().unwrap();
            hot_reads_survive_read_only_session(config).await;
            eprintln!("Verified read-only-session hot read contract against schema {schema_name}");
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn hot_reads_survive_read_only_session(config: PgPoolConfig) {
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

#[tokio::test]
async fn postgres_pool_rejects_missing_configured_schema() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(), Ok("1"));
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::unique_name("pm_absent");
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname=$1)")
            .bind(&schema)
            .fetch_one(admin.pool())
            .await
            .unwrap();
    assert!(!exists);
    admin.health_check().await.unwrap();
    admin.close().await;

    let config = PgPoolConfig {
        acquire_timeout: Duration::from_secs(1),
        ..PgPoolConfig::new(dsn).with_schema(schema)
    };
    assert!(
        PgPoolHandle::connect(&config).await.is_err(),
        "eager pool opened a connection in the wrong schema"
    );
    let lazy = PgPoolHandle::connect_lazy(&config).unwrap();
    assert!(
        lazy.health_check().await.is_err(),
        "lazy pool reported healthy while using the wrong schema"
    );
    lazy.close().await;
}

/// #410 §5: member keys match as literal prefixes, never as LIKE patterns.
///
/// `list_active_leases` used to build `claimed_by LIKE '<member_key>:%'`, so a member
/// key containing `_` (e.g. `a_b`) also matched a wildcard-sibling member (`axb:1`) and
/// leaked its lease. The query now matches `strpos(claimed_by, '<member_key>:') = 1`.
#[tokio::test]
async fn postgres_member_lease_prefix_is_literal() {
    let Ok(dsn) = env::var("PROOFMESH_DATABASE_URL") else {
        if env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref() == Ok("1") {
            panic!("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL");
        }
        eprintln!(
            "Skipping PostgreSQL member-lease prefix contract (PROOFMESH_DATABASE_URL unset)"
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_lease_prefix").await;
    let config = PgPoolConfig {
        statement_timeout: Some(Duration::from_secs(5)),
        ..PgPoolConfig::new(dsn).with_schema(schema.clone())
    };
    let local = tokio::task::LocalSet::new();
    let result = local
        .run_until(local.spawn_local(async move {
            bootstrap::migrate(&config).await;
            let schema_name = config.schema.clone().unwrap();
            member_lease_prefix_is_literal(config).await;
            eprintln!("Verified member-lease literal-prefix contract against schema {schema_name}");
        }))
        .await;
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}

async fn member_lease_prefix_is_literal(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    for statement in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source)
            VALUES ('t','Demo','True','["Mathlib"]','lean','owner','[]','[]','merged')"#,
        r#"INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('t','root','VERIFIED','True','[]')"#,
        r#"INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports,depends_on,lease_expires_at,
                lease_epoch,claimed_by,model_id,harness,dispatch_paused)
            VALUES ('t','lease_underscore','root','LEASED','True','[]','[]',101,1,'a_b:1','model','cli',0),
                   ('t','lease_wildcard','root','LEASED','True','[]','[]',101,1,'axb:1','model','cli',0)"#,
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let repo = PgRepositories::new(pool.clone());
    // `_` in "a_b" is a literal character, not a LIKE single-char wildcard: the query
    // must not pick up the wildcard-sibling member's "axb:1" lease.
    let leases = repo.list_active_leases("a_b", 100.).await.unwrap();
    assert_eq!(
        leases.len(),
        1,
        "a member key containing `_` must not match a wildcard-sibling lease"
    );
    assert_eq!(leases[0].node_id, "lease_underscore");
    // A plain member key still resolves to exactly its own lease.
    let plain = repo.list_active_leases("axb", 100.).await.unwrap();
    assert_eq!(plain.len(), 1);
    assert_eq!(plain[0].node_id, "lease_wildcard");
}

async fn check_note_pages(pool: &PgPoolHandle, repo: &PgRepositories) {
    assert_eq!(
        repo.list_task_notes("t", 2, None, None, None)
            .await
            .unwrap()
            .1,
        0
    );
    sqlx::query("INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at)
        VALUES ('t',NULL,'a','prover','question','peer','first',1),
               ('t','root','a','prover','proof_idea','peer','second',2),
               ('t','root','a','prover','proof_idea','peer','third',3),
               ('t','done','a','planner','planner_broadcast','authoritative','fourth',4)")
        .execute(pool.pool()).await.unwrap();
    let (page, latest) = repo
        .list_task_notes("t", 2, None, None, None)
        .await
        .unwrap();
    assert_eq!((&*page[0].content, &*page[1].content), ("third", "fourth"));
    assert_eq!(latest, page[1].note_id);
    let (page, high) = repo
        .list_task_notes("t", 1, Some(0), Some("proof_idea"), Some("root"))
        .await
        .unwrap();
    assert_eq!(page[0].content, "second");
    assert_eq!(high, latest);
    let (rest, _) = repo
        .list_task_notes("t", 2, Some(page[0].note_id), None, Some("root"))
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].content, "third");
    let (empty, high) = repo
        .list_task_notes("t", 1, Some(latest), None, None)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(high, latest);
    assert_eq!(
        repo.note_node_task("root").await.unwrap().as_deref(),
        Some("t")
    );
    assert_eq!(repo.note_node_task("absent").await.unwrap(), None);
}

async fn check_summary_activity(pool: &PgPoolHandle, repo: &PgRepositories) {
    let all = TaskListFilter::default();
    let before = repo.task_summaries(100., &all).await.unwrap();
    let mut writer = pool.begin_read_write().await.unwrap();
    for statement in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners)
            VALUES ('notes','N','True','[]','lean','other','[]'),
                   ('plans','P','True','[]','lean','other','[]'),
                   ('jobs','J','True','[]','lean','other','["co"]'),
                   ('empty','E','True','[]','lean','co','[]'),
                   ('dispatch','D','True','[]','lean','other','[]')"#,
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('dispatch','removed','PRUNED','True','[]'),
                   ('plans','target','OPEN','True','[]'),
                   ('jobs','parent','VERIFIED','True','[]'),
                   ('jobs','child','OPEN','True','[]')",
        "INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('jobs','parent','child')",
        "INSERT INTO dispatch_events(node_id,actor,paused,category,reason,created_at)
            VALUES ('removed','member',1,'normal','',94)",
        "INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
            VALUES ('notes','a','prover','question','peer','first',96),
                   ('notes','a','prover','question','peer','second',95),
                   ('jobs','a','prover','question','peer','older',97),
                   ('t','a','prover','question','peer','tie',92)",
        "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,status,
                child_specs,glue_proof,rationale,target_version,created_at)
            VALUES ('plan1','plans','target','a','PENDING','[]','trivial','split',1,93),
                   ('plan2','plans','target','b','PENDING','[]','trivial','split',1,97),
                   ('plan3','plans','target','c','REJECTED','[]','trivial','split',1,99)",
        "INSERT INTO external_verification_jobs(job_id,operation,node_id,task_id,node_version,
                lease_epoch,agent_id,member_id,submission_id,request_digest,payload_json,verifier_target,
                verifier_request_id,verifier_request_json,status,pending,created_at,updated_at)
            VALUES ('vj_'||repeat('a',32),'submit_proof','child','jobs',1,1,'a','m','s1','d','{}',
                    'trusted','r1','{}','DONE',false,10,98),
                   ('vj_'||repeat('b',32),'submit_proof','child','jobs',1,1,'a','m','s2','d','{}',
                    'trusted','r2','{}','QUEUED',true,20,93)",
    ] {
        sqlx::query(statement).execute(&mut *writer).await.unwrap();
    }
    assert_eq!(repo.task_summaries(100., &all).await.unwrap(), before);
    writer.commit().await.unwrap();

    let rows = repo.task_summaries(100., &all).await.unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.task_id.as_str(),
                r.recent_activity_at,
                r.pending_replan_proposals,
                r.total_leaves,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("dispatch", Some(94.), 0, 0),
            ("empty", None, 0, 0),
            ("jobs", Some(98.), 0, 1),
            ("notes", Some(96.), 0, 0),
            ("plans", Some(99.), 2, 1),
            ("t", Some(92.), 1, 4),
        ]
    );
    assert_eq!(rows[5], before[0]);
    let managed = TaskListFilter {
        managed_member: Some("co".into()),
    };
    assert_eq!(
        repo.task_summaries(100., &managed).await.unwrap(),
        [rows[1].clone(), rows[2].clone(), rows[5].clone()]
    );
}

async fn check_failure_pages(pool: &PgPoolHandle, repo: &PgRepositories) {
    // The existing fixture includes closed and leased nodes. Add repeated strategies,
    // two retained versions of a pruned node and a newer row from another task.
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('other','Other','True','[]','lean')",
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('other','foreignNode','OPEN','True','[]')",
        "UPDATE nodes SET version = 2 WHERE node_id = 'pruned'",
        "INSERT INTO negative_cache(id,node_id,version,failure_class,strategy_fingerprint,
             tried_approach,lean_error_digest,verifiable_fact,recommended_action,
             model_family,compiler_fact,compiler_digest,count_counterexample)
         SELECT id,node_id,version,class,fp,'try','','','','','','','{}'
         FROM (VALUES (7,'pruned',1,'LOCAL_STUCK','a%_b'), (8,'pruned',1,'LOCAL_STUCK','a%_b'),
              (9,'pruned',2,'LOCAL_STUCK','aXXb'), (10,'pruned',1,'TACTIC_TIMEOUT','a%_b'),
              (11,'foreignNode',1,'LOCAL_STUCK','a%_b')) AS f(id,node_id,version,class,fp)",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let mut query = ListFailureHistoryQuery {
        task_id: "t".into(),
        limit: 2,
        ..Default::default()
    };
    let page = repo.list_failure_history(&query, 100.).await.unwrap();
    let ids = |page: &pm_domain::FailureHistoryPage| {
        page.entries
            .iter()
            .map(|entry| entry.record.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&page), [10, 9, 8]);
    assert_eq!(page.entries[0].current_version, 2);
    assert_eq!(page.entries[0].record.version, 1);
    assert_eq!(
        page.failures,
        repo.task_failure_history("t", 100.).await.unwrap()
    );
    query.node_id = Some("pruned".into());
    query.version = Some(1);
    query.strategy_fingerprint = Some("a%_b".into());
    query.failure_class = Some("LOCAL_STUCK".into());
    let page = repo.list_failure_history(&query, 100.).await.unwrap();
    assert_eq!(ids(&page), [8, 7]);
    query.before_id = Some(8);
    assert_eq!(
        ids(&repo.list_failure_history(&query, 100.).await.unwrap()),
        [7]
    );
    query.version = Some(i64::MAX);
    assert!(repo
        .list_failure_history(&query, 100.)
        .await
        .unwrap()
        .entries
        .is_empty());
    query.node_id = Some("foreignNode".into());
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::Conflict(_))
    ));
    query.node_id = Some("missing".into());
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::NotFound(_))
    ));
    query.task_id = "absent".into();
    query.node_id = None;
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::NotFound(_))
    ));
}
