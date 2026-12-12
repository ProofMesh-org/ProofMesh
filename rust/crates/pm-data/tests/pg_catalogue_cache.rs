//! Disposable-schema integration test. All catalogue data are synthetic.
use pm_data::{
    goldbach_sync::catalogue_cache::{Plan, Resolution, Snapshot},
    DataError, PgPoolConfig, PgPoolHandle,
};
use pm_domain::{gateway_catalogue::DeskSnapshot, GoldbachCatalogue, GoldbachCatalogueEntry};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE: &str = "goldbach_gateway_catalogue";

#[tokio::test]
async fn complete_gateway_catalogue_and_checkpoint_commit_together() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let schema = format!(
        "pm_cache_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    pm_data::ensure_migration_schema(&admin, &schema)
        .await
        .unwrap();
    let config = PgPoolConfig::new(&dsn).with_schema(&schema);
    let local = tokio::task::LocalSet::new();
    let task = local.spawn_local(exercise(config));
    let result = local.run_until(task).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    result.unwrap();
}

async fn settings(pool: &PgPoolHandle) -> Vec<(String, String, i64)> {
    sqlx::query_as("SELECT name,value,version FROM runtime_settings ORDER BY name")
        .fetch_all(pool.pool())
        .await
        .unwrap()
}

async fn plan(pool: &PgPoolHandle, at: f64) -> Plan<'_> {
    with_metadata(
        pool,
        at,
        json!({"proved":false,"statement_sha256":"synthetic"}),
    )
    .await
}
async fn with_metadata(pool: &PgPoolHandle, at: f64, mut row: serde_json::Value) -> Plan<'_> {
    row["id"] = json!("L-admitted");
    let existing: GoldbachCatalogue = ["L-admitted", "L-legacy"]
        .into_iter()
        .map(|id| {
            (
                id.to_owned(),
                GoldbachCatalogueEntry::from_task(format!("root-{id}"), true, 10, vec![]),
            )
        })
        .collect();
    let manifest = json!({"catalogue_revision":"a".repeat(40),
        "gaps":[row]});
    let registry = json!({"gaps":[]});
    let active = [
        json!({"id":"L-admitted","points":0,"readiness":"ready","extra":"omit"}),
        json!({"id":"L-waiting","statement":"True","file":"lean/Conjectures/Demo/Gap.lean"}),
    ];
    let desk = DeskSnapshot {
        problem: "goldbach",
        manifest: &manifest,
        registry: &registry,
        active: &active,
        available: Some(2),
    };
    Snapshot::load(pool, at)
        .await
        .unwrap()
        .plan(&[desk], &existing)
        .unwrap()
}

fn confirmed(id: &str, statement: &str) -> (String, Resolution) {
    (
        id.into(),
        Resolution::Confirmed {
            root: format!("root-{id}"),
            gap: json!({"id":id,"module":"Conjectures.Demo.Gap","statement":statement,
            "file":"lean/Conjectures/Demo/Gap.lean","imports":[],
            "claims_closed":false,"depth":null,"unrelated":"omit"}),
            inactive: false,
            claims_only_pause: false,
        },
    )
}

fn complete() -> Vec<(String, Resolution)> {
    vec![
        confirmed("L-admitted", "True"),
        ("L-waiting".into(), Resolution::Excluded),
    ]
}

async fn exercise(config: PgPoolConfig) {
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    pm_data::apply_schema_migrations(&pool, &pm_data::load_schema_bundle().unwrap(), 1.)
        .await
        .unwrap();
    sqlx::raw_sql(
        r#"
        INSERT INTO runtime_settings(name,value,version) VALUES
          ('goldbach_host_sync_state','{"schema_version":1,"retry_after":9000}',5),
          ('goldbach_sync_state','{"legacy":true}',7);
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
          VALUES('L-admitted','Conjectures.Demo.Gap','True','[]','lean');
        INSERT INTO nodes(node_id,task_id,statement,imports)
          VALUES('root-L-admitted','L-admitted','True','[]');
    "#,
    )
    .execute(pool.pool())
    .await
    .unwrap();

    // Incomplete reconciliation leaves neither a discovery map nor a watermark.
    let before = settings(&pool).await;
    assert_eq!(Snapshot::load(&pool, 10.).await.unwrap().version(), 0);
    let pending = plan(&pool, 10.).await;
    assert!(pending.items()["L-waiting"].registered.is_some());
    assert!(matches!(
        pending.apply(vec![confirmed("L-admitted", "True")]).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(settings(&pool).await, before);

    let stale_insert = plan(&pool, 11.).await;
    let first = plan(&pool, 10.).await.apply(complete()).await.unwrap();
    assert_eq!(first.version(), 1);
    assert_eq!(first.progress().full_sync_runs, 1);
    assert_eq!(first.progress().last_full_sync_at, 10.);
    let after_insert = settings(&pool).await;
    assert!(matches!(
        stale_insert.apply(complete()).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(settings(&pool).await, after_insert);

    let stored = Snapshot::load(&pool, 20.).await.unwrap();
    assert_eq!(stored.version(), 1);
    let mut legacy = stored.document().clone();
    let entries = legacy["catalogue"].as_object().unwrap();
    assert_eq!(entries.len(), 1);
    let admitted = &entries["L-admitted"];
    assert_eq!(admitted["root"], "root-L-admitted");
    assert_eq!(admitted["revision"], "synthetic");
    assert_eq!(admitted["points"], 0);
    assert!(admitted["gap"].get("unrelated").is_none());
    assert!(admitted.get("extra").is_none());
    assert_eq!(
        legacy["first_seen"],
        json!({"L-admitted":10.0,"L-waiting":10.0})
    );
    assert_eq!(
        legacy["public_details"],
        json!({"L-admitted":{
            "gap":admitted["gap"],"revision":"synthetic","catalogue_revision":"a".repeat(40)
        }})
    );

    // A legacy detail writer changes just the cache version.
    let stale_cache = plan(&pool, 20.).await;
    legacy["public_details"]["L-waiting"] = json!({"revision":"retained","gap":{"id":"L-waiting"}});
    legacy["first_seen"]["L-historical"] = json!(0);
    legacy["catalogue"]["L-legacy"] =
        json!({"problem":"other","inactive":true,"refresh_failed":true});
    legacy["extension"] = json!({"preserve":true});
    sqlx::query("UPDATE runtime_settings SET value=$1,version=version+1 WHERE name=$2")
        .bind(legacy.to_string())
        .bind(CACHE)
        .execute(pool.pool())
        .await
        .unwrap();
    let after_legacy = settings(&pool).await;
    assert!(matches!(
        stale_cache.apply(complete()).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(settings(&pool).await, after_legacy);
    // A missing statement revision must preserve the last verified detail.
    let second = with_metadata(&pool, 30., json!({"proved":false}))
        .await
        .apply(complete())
        .await
        .unwrap();
    legacy["catalogue"]["L-admitted"]["revision"] = json!(null);
    assert_eq!(second.progress().full_sync_runs, 2);
    assert_eq!(second.version(), 2);
    pool.close().await;
    let pool = PgPoolHandle::connect(&config).await.unwrap();
    let resumed = Snapshot::load(&pool, 31.).await.unwrap();
    assert_eq!(resumed.version(), 3);
    assert_eq!(resumed.document(), &legacy);

    // Missing Host tasks, bad frozen contracts, duplicate and foreign IDs.
    let baseline = settings(&pool).await;
    for row in [
        json!({}),
        json!({"proved":false,"statement_sha256":{"unrelated":"omit"}}),
        json!({"proved":false,"generated":true,"depth":1}),
        json!({"proved":false,"generated":true,"depth":null}),
        json!({"proved":false,"statement":"False","file":"lean/Conjectures/Demo/Gap.lean"}),
    ] {
        let mut decisions = complete();
        if let Resolution::Confirmed { gap, .. } = &mut decisions[0].1 {
            gap["depth"] = json!(3);
        }
        assert!(
            matches!(
                with_metadata(&pool, 32., row.clone())
                    .await
                    .apply(decisions)
                    .await,
                Err(DataError::Conflict(_))
            ),
            "{row}"
        );
        assert_eq!(settings(&pool).await, baseline);
    }
    for (field, value) in [
        ("file", json!("lean/Conjectures/Demo/Other.lean")),
        ("imports", json!(["Other"])),
        ("imports", json!([{"name":"Other"}])),
        ("shared_prelude", json!("unexpected")),
        ("statement", json!("/- unsupported -/ True")),
    ] {
        let mut decisions = complete();
        if let Resolution::Confirmed { gap, .. } = &mut decisions[0].1 {
            gap[field] = value;
        }
        assert!(
            matches!(
                plan(&pool, 32.).await.apply(decisions).await,
                Err(DataError::Conflict(_))
            ),
            "{field}"
        );
        assert_eq!(settings(&pool).await, baseline);
    }
    sqlx::query("UPDATE tasks SET shared_prelude='changed' WHERE task_id='L-admitted'")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(matches!(
        plan(&pool, 32.).await.apply(complete()).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(settings(&pool).await, baseline);
    // Earlier scans accepted a legacy omission. Check an explicit Mathlib too.
    sqlx::query(
        r#"UPDATE tasks SET shared_prelude='',imports='["Mathlib"]' WHERE task_id='L-admitted'"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let mut closed = complete();
    if let Resolution::Confirmed { gap, .. } = &mut closed[0].1 {
        gap["claims_closed"] = json!(true);
    }
    for results in [
        closed,
        vec![
            confirmed("L-admitted", "True"),
            confirmed("L-admitted", "True"),
        ],
        vec![
            confirmed("L-admitted", "True"),
            ("L-foreign".into(), Resolution::Excluded),
        ],
        vec![
            confirmed("L-admitted", "True"),
            confirmed("L-waiting", "True"),
        ],
        vec![
            confirmed("L-admitted", "False"),
            ("L-waiting".into(), Resolution::Excluded),
        ],
    ] {
        assert!(matches!(
            plan(&pool, 32.).await.apply(results).await,
            Err(DataError::Conflict(_))
        ));
        assert_eq!(settings(&pool).await, baseline);
    }

    // Only the Gateway cursor changes. Even a successful cache UPDATE must
    // roll back when the checkpoint compare-and-set loses.
    let stale_cursor = with_metadata(
        &pool,
        40.,
        json!({"proved":false,"statement_sha256":"stale"}),
    )
    .await;
    let deferred = plan(&pool, 41.).await.defer(60.).await.unwrap();
    assert_eq!(deferred.progress().full_sync_runs, 2);
    assert_eq!(deferred.progress().retry_after, 60.);
    assert!(matches!(
        Snapshot::load(&pool, 59.).await,
        Err(DataError::Conflict(_))
    ));
    let after_defer = settings(&pool).await;
    assert!(matches!(
        stale_cursor.apply(complete()).await,
        Err(DataError::Conflict(_))
    ));
    assert_eq!(settings(&pool).await, after_defer);
    let final_scan = with_metadata(
        &pool,
        60.,
        json!({"proved":false,"generated":true,"depth":2,"statement_sha256":"next"}),
    )
    .await
    .apply(complete())
    .await
    .unwrap();
    let published = Snapshot::load(&pool, 60.).await.unwrap();
    let doc = published.document();
    let gap = &doc["catalogue"]["L-admitted"]["gap"];
    assert_eq!(gap["depth"], 2);
    assert_eq!(
        doc["public_details"]["L-admitted"],
        json!({"gap":gap,"revision":"next","catalogue_revision":"a".repeat(40)})
    );
    assert_eq!(
        doc["public_details"]["L-waiting"],
        legacy["public_details"]["L-waiting"]
    );
    assert_eq!(final_scan.progress().retry_after, 0.);
    assert_eq!(final_scan.progress().last_full_sync_at, 60.);
    assert_eq!(final_scan.progress().full_sync_runs, 3);
    assert_eq!(final_scan.progress().priority_sync_runs, 0);
    assert_eq!(published.version(), 4);
    let after = settings(&pool).await;
    for row in before {
        assert!(after.contains(&row));
    }

    for raw in [
        "{",
        r#"{"catalogue":[]}"#,
        r#"{"first_seen":false}"#,
        r#"{"public_details":[]}"#,
        r#"{"schema_version":2}"#,
    ] {
        sqlx::query("UPDATE runtime_settings SET value=$1,version=version+1 WHERE name=$2")
            .bind(raw)
            .bind(CACHE)
            .execute(pool.pool())
            .await
            .unwrap();
        let damaged = settings(&pool).await;
        assert!(matches!(
            Snapshot::load(&pool, 70.).await,
            Err(DataError::Decode(_))
        ));
        assert_eq!(settings(&pool).await, damaged);
    }
}
