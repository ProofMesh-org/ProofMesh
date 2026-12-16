//! Real PostgreSQL 16 integration contract for `search_verified_lemmas`:
//! multi-token AND pushdown, `ESCAPE '\'` literal `%`/`_` matching, `tag` and
//! `only_merged` (including `GOLDBACH_PROVED`) filtering, `include_proof`
//! projection, and `tool-kit` / merged / root priority ordering.

use pm_data::{McpReadRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::SearchVerifiedLemmasQuery;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

async fn setup_schema(dsn: &str) -> (String, PgPoolHandle, PgRepositories) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let schema = format!("pm_lemmas_{}_{}", std::process::id(), nanos % 1_000_000_000);
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    admin.close().await;

    let pool = PgPoolHandle::connect(&PgPoolConfig {
        max_connections: 8,
        acquire_timeout: Duration::from_secs(5),
        statement_timeout: Some(Duration::from_secs(10)),
        ..PgPoolConfig::new(dsn).with_schema(&schema)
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
    let repo = PgRepositories::new(pool.clone());
    (schema, pool, repo)
}

async fn teardown_schema(dsn: &str, schema: &str, pool: PgPoolHandle) {
    pool.close().await;
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(dsn))
        .await
        .unwrap();
    sqlx::query(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn postgres_search_verified_lemmas_contract() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup_schema(&dsn).await;

    for stmt in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,tags)
           VALUES
           ('L-active-early','Active.Mod','True','["Mathlib"]','lean','ACTIVE','["sieve"]'),
           ('L-gp-proved','Goldbach.Proved','True','["Mathlib"]','lean','GOLDBACH_PROVED','["goldbach"]'),
           ('L-z-toolkit','Toolkit.Weil','True','["Mathlib"]','lean','MERGED','["tool-kit","kloosterman"]'),
           ('L-archived','Arch.Mod','True','["Mathlib"]','lean','ARCHIVED','["tool-kit"]')"#,
        r#"INSERT INTO nodes(node_id,task_id,parent_node_id,status,statement,imports,depends_on,contributor,verified_body)
           VALUES
           ('root_a','L-active-early',NULL,'DECOMPOSED','root_active','["Mathlib"]','[]',NULL,NULL),
           ('n_gp','L-gp-proved',NULL,'VERIFIED','lemma alpha_100%_bound_gp : True','["Mathlib"]','[]','carol','by exact goldbach_step'),
           ('n_tk','L-z-toolkit',NULL,'VERIFIED','lemma alpha_100%_bound_tk : kloosterman_sum ≤ 2','["Mathlib"]','[]','alice','by exact weil_step'),
           ('n_arch','L-archived',NULL,'VERIFIED','lemma alpha_100%_bound_arch : True','["Mathlib"]','[]','dan','by trivial')"#,
        r#"INSERT INTO nodes(node_id,task_id,parent_node_id,status,statement,imports,depends_on,contributor,verified_body)
           VALUES
           ('n_active','L-active-early','root_a','VERIFIED','lemma alpha_100%_bound : x % 2 = 0','["Mathlib"]','[]','bob','by omega'),
           ('n_active_false_like','L-active-early','root_a','VERIFIED','lemma alphaX1000Xbound : True','["Mathlib"]','[]','bob','by trivial'),
           ('n_open','L-z-toolkit','n_tk','OPEN','lemma alpha_100%_bound_open : True','["Mathlib"]','[]',NULL,NULL)"#,
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }

    // 1. Literal `%` and `_` escaping + multi-token AND + SQL priority ordering (tool-kit > GOLDBACH_PROVED > ACTIVE).
    let hits = repo
        .search_verified_lemmas(&SearchVerifiedLemmasQuery {
            tokens: vec!["alpha_100%".into(), "bound".into()],
            task_id: None,
            tag: None,
            only_merged: false,
            include_proof: false,
            limit: 10,
        })
        .await
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.node_id.as_str()).collect();
    assert_eq!(ids, vec!["n_tk", "n_gp", "n_active"]);
    assert!(
        hits.iter().all(|h| h.verified_body.is_empty()),
        "include_proof=false must not fetch verified_body"
    );

    // 2. only_merged=true includes BOTH MERGED and GOLDBACH_PROVED, excludes ACTIVE and ARCHIVED.
    let merged = repo
        .search_verified_lemmas(&SearchVerifiedLemmasQuery {
            tokens: vec!["alpha_100%".into()],
            task_id: None,
            tag: None,
            only_merged: true,
            include_proof: true,
            limit: 10,
        })
        .await
        .unwrap();
    let merged_ids: Vec<&str> = merged.iter().map(|h| h.node_id.as_str()).collect();
    assert_eq!(merged_ids, vec!["n_tk", "n_gp"]);
    assert_eq!(merged[0].verified_body, "by exact weil_step");
    assert_eq!(merged[1].verified_body, "by exact goldbach_step");

    // 3. Tag prefilter + multi-token narrows strictly to the toolkit node.
    let tagged = repo
        .search_verified_lemmas(&SearchVerifiedLemmasQuery {
            tokens: vec!["kloosterman_sum".into(), "alpha_100%".into()],
            task_id: None,
            tag: Some("tool-kit".into()),
            only_merged: true,
            include_proof: false,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(tagged.len(), 1);
    assert_eq!(tagged[0].node_id, "n_tk");

    teardown_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn postgres_search_verified_lemmas_exact_tag_survives_500_candidate_boundary() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup_schema(&dsn).await;

    for stmt in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,tags)
           SELECT 'L-a-sieve-extra-' || lpad(g::text, 4, '0'),
                  'Sieve.Extra', 'True', '["Mathlib"]', 'lean', 'ACTIVE', '["sieve-extra"]'
           FROM generate_series(0, 499) AS g"#,
        r#"INSERT INTO nodes(node_id,task_id,parent_node_id,status,statement,imports,depends_on,contributor,verified_body)
           SELECT 'n_extra_' || lpad(g::text, 4, '0'),
                  'L-a-sieve-extra-' || lpad(g::text, 4, '0'),
                  NULL, 'VERIFIED', 'demo lemma ' || g::text, '["Mathlib"]', '[]', 'bob', 'by omega'
           FROM generate_series(0, 499) AS g"#,
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,tags)
           VALUES ('L-z-sieve','Sieve.Main','True','["Mathlib"]','lean','ACTIVE','["sieve"]')"#,
        r#"INSERT INTO nodes(node_id,task_id,parent_node_id,status,statement,imports,depends_on,contributor,verified_body)
           VALUES ('n_sieve','L-z-sieve',NULL,'VERIFIED','demo sieve lemma','["Mathlib"]','[]','bob','by omega')"#,
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }

    let hits = repo
        .search_verified_lemmas(&SearchVerifiedLemmasQuery {
            tokens: vec!["demo".into()],
            task_id: None,
            tag: Some("SIEVE".into()),
            only_merged: false,
            include_proof: false,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].node_id, "n_sieve");

    teardown_schema(&dsn, &schema, pool).await;
}

#[tokio::test]
async fn postgres_search_verified_lemmas_toolkit_priority_uses_exact_tag_element() {
    let Some(dsn) = test_dsn() else {
        return;
    };
    let (schema, pool, repo) = setup_schema(&dsn).await;

    for stmt in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,tags)
           VALUES
           ('L-a-not-toolkit','Not.Toolkit','True','["Mathlib"]','lean','MERGED','["not-tool-kit"]'),
           ('L-z-toolkit','Real.Toolkit','True','["Mathlib"]','lean','MERGED','["tool-kit"]')"#,
        r#"INSERT INTO nodes(node_id,task_id,parent_node_id,status,statement,imports,depends_on,contributor,verified_body)
           VALUES
           ('n_not','L-a-not-toolkit',NULL,'VERIFIED','demo lemma not','["Mathlib"]','[]','bob','by omega'),
           ('n_tk','L-z-toolkit',NULL,'VERIFIED','demo lemma tk','["Mathlib"]','[]','bob','by omega')"#,
    ] {
        sqlx::query(stmt).execute(pool.pool()).await.unwrap();
    }

    let hits = repo
        .search_verified_lemmas(&SearchVerifiedLemmasQuery {
            tokens: vec!["demo".into()],
            task_id: None,
            tag: None,
            only_merged: false,
            include_proof: false,
            limit: 10,
        })
        .await
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.node_id.as_str()).collect();
    assert_eq!(ids, vec!["n_tk", "n_not"]);

    teardown_schema(&dsn, &schema, pool).await;
}
