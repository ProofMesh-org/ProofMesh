//! Set PROOFMESH_DATABASE_URL to run against a disposable schema on PostgreSQL 16.

#[path = "../common/bootstrap.rs"]
mod bootstrap;
#[path = "../common/mod.rs"]
mod common;
mod hot_reads;
#[path = "../common/live_snapshot.rs"]
mod live_snapshot;
mod read_contract;
#[path = "../common/test_schema.rs"]
mod test_schema;

use hot_reads::{hot_reads_survive_read_only_session, hot_reads_write_nothing};
use pm_data::{
    AuthRepository, ClusterRepository, DataError, McpReadRepository, NodeWriteRepository,
    PgPoolConfig, PgPoolHandle, PgRepositories, TaskRepository,
};
use pm_domain::{ListFailureHistoryQuery, NoticeFeedQuery, TaskListFilter};
use read_contract::exercise;
use sqlx::Row;
use std::{
    env,
    time::{Duration, Instant},
};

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
