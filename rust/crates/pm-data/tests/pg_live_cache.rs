//! Heavy live inputs must stay consistent with the caller's database snapshot.
#[path = "common/bootstrap.rs"]
mod bootstrap;
#[path = "common/test_schema.rs"]
mod test_schema;

use pm_data::{ClusterRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::LiveInventoryCounts;
use serde_json::{json, Value};

fn capabilities(second: &str) -> String {
    json!({
        "modules":["Mathlib", second], "l2_modules":["Std"], "toolchain":"lean",
        "module_builds":{"Mathlib":"x".repeat(8000)}, "cached_overlays":(0..12).collect::<Vec<_>>(),
        "certificate_module_builds":{"ignored":"x".repeat(512)}, "certificate_modules":["Heavy"],
        "module_count":400, "cached_overlay_count":999
    })
    .to_string()
}

async fn exercise(pool: PgPoolHandle) {
    let db = pool.pool();
    let original = capabilities("αβ");
    let source = "x\r\ny\u{85}z\u{2028}\u{1f}\u{2029}";
    sqlx::query(
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner)
        VALUES ('demo','Demo','True','[]','lean','planner')",
    )
    .execute(db)
    .await
    .unwrap();
    // Cross both source and inventory batch boundaries. The unused text column
    // in each state is intentionally populated and must never affect the sum.
    sqlx::query("INSERT INTO nodes(task_id,node_id,status,statement,imports,contributor,verified_body,verified_helpers,glue_proof,glue_helpers)
        SELECT 'demo','n'||i,CASE WHEN i%2=0 THEN 'VERIFIED' ELSE 'DECOMPOSED' END,
            'True','[]','Ada',$1,repeat('h',5000),'a',E'b\\nc\\n\\nd\\ne'
        FROM generate_series(0,66) i").bind(source).execute(db).await.unwrap();
    sqlx::query(
        "INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at,capabilities)
        SELECT 'w'||i,'lean',90,$1 FROM generate_series(0,33) i",
    )
    .bind(&original)
    .execute(db)
    .await
    .unwrap();
    let repo = PgRepositories::new(pool.clone());
    let snapshot = repo.live_projection(100., 30., false).await.unwrap();
    let hot = repo
        .clone()
        .live_projection(100., 30., false)
        .await
        .unwrap();
    assert_eq!(snapshot, hot);
    let board = repo.leaderboard_projection(100., 30.).await.unwrap();
    assert!(board.verifiers.is_empty());
    assert_eq!(board.contributions, hot.contributions);
    assert_eq!(board.tasks, hot.tasks);
    assert_eq!(board.totals, hot.totals);
    assert_eq!(hot.verifiers.len(), 34);
    for w in &hot.verifiers {
        assert_eq!(
            w.live_inventory,
            Some(LiveInventoryCounts {
                modules: 2,
                l2_modules: 1,
                overlays: 12
            })
        );
        assert!(w.capabilities_json.len() < 1024);
        let caps: Value = serde_json::from_str(&w.capabilities_json).unwrap();
        assert_eq!(caps["cached_overlays"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
        assert!(caps.get("modules").is_none());
        assert!(caps.get("module_builds").is_none());
        assert!(caps.get("certificate_module_builds").is_none());
        assert_eq!(caps["toolchain"], "lean");
    }
    assert_eq!(hot.contributions.nodes.len(), 67);
    for n in &hot.contributions.nodes {
        assert_eq!(
            n.proof_lines,
            Some(if n.status == "VERIFIED" { 4 } else { 5 })
        );
        assert!(n.verified_helpers.is_empty() && n.verified_body.is_none());
        assert!(n.glue_helpers.is_empty() && n.glue_proof.is_none());
        assert_eq!(n.statement, "True");
    }
    // A heartbeat-only update must fetch the new counters without retransmitting the arrays.
    sqlx::query(
        "UPDATE verifier_workers SET last_heartbeat_at=99,active_jobs=1 WHERE worker_id='w0'",
    )
    .execute(db)
    .await
    .unwrap();
    let online = repo.online_projection(100., 30.).await.unwrap();
    assert_eq!(online.verifiers[0].active_jobs, 1);
    assert_eq!(online.verifiers[0].last_heartbeat_at, 99.);
    assert_eq!(
        online.verifiers[0].live_inventory,
        hot.verifiers[0].live_inventory
    );
    assert_eq!(
        online.verifiers[0].capabilities_json,
        hot.verifiers[0].capabilities_json
    );

    // Do not trust matching byte lengths, user-provided counts, or node versions.
    let changed = original.replace("\"Mathlib\",\"αβ\"", "\"Mathlibαβ\"   ");
    assert_ne!(changed, original);
    assert_eq!(changed.len(), original.len());
    sqlx::query("UPDATE verifier_workers SET capabilities=$1 WHERE worker_id='w0'")
        .bind(&changed)
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET verified_helpers=E'h\\nh'||repeat(' ',4997) WHERE node_id='n0'")
        .execute(db)
        .await
        .unwrap();
    sqlx::query("UPDATE nodes SET contributor=NULL WHERE node_id='n1'")
        .execute(db)
        .await
        .unwrap();
    let changed_view = repo.live_projection(100., 30., true).await.unwrap();
    assert_eq!(changed_view.verifiers[0].live_inventory.unwrap().modules, 1);
    let node = |id: &str| {
        changed_view
            .contributions
            .nodes
            .iter()
            .find(|n| n.node_id == id)
            .unwrap()
    };
    assert_eq!(node("n0").proof_lines, Some(5));
    assert_eq!(node("n1").proof_lines, None);
    assert_eq!(node("n2").proof_lines, Some(4));
    let stored: String =
        sqlx::query_scalar("SELECT capabilities FROM verifier_workers WHERE worker_id='w0'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(stored, changed);
    sqlx::query("UPDATE verifier_workers SET capabilities=CASE WHEN worker_id='w0' THEN '{}' ELSE repeat('?',5000) END")
        .execute(db).await.unwrap();
    let legacy = repo.cluster_live_snapshot(100., 30.).await.unwrap();
    assert!(legacy.verifiers.iter().all(|w| w.live_inventory.is_none()));
    assert_eq!(legacy.verifiers[0].capabilities_json, "{}");
    assert_eq!(legacy.verifiers[1].capabilities_json, "?".repeat(5000));
    pool.close().await;
}

#[tokio::test]
async fn pg_live_projection_matches_current_sources() {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1")
        );
        return;
    };
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    let schema = test_schema::create(&admin, "pm_live_inputs").await;
    let config = PgPoolConfig::new(dsn).with_schema(schema.clone());
    let result = tokio::task::LocalSet::new()
        .run_until(async {
            tokio::task::spawn_local(async move {
                bootstrap::migrate(&config).await;
                exercise(PgPoolHandle::connect(&config).await.unwrap()).await;
            })
            .await
        })
        .await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(admin.pool())
        .await
        .unwrap();
    admin.close().await;
    result.unwrap();
}
