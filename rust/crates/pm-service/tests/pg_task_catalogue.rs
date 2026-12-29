//! Task catalogue response semantics through the PostgreSQL repository.
use pm_data::{PgPoolConfig, PgPoolHandle, PgRepositories, TaskRepository};
use pm_domain::{DomainError, TaskQuery};
use pm_service::auth::AuthContext;
use pm_service::live::tiers::TierConfig;
use pm_service::workbench::WorkbenchService;
use std::collections::BTreeSet;

struct Cleanup {
    admin: PgPoolHandle,
    schema: String,
}
impl Cleanup {
    async fn finish(self) {
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }
}
async fn fixture() -> Option<(PgPoolHandle, Cleanup)> {
    let Ok(dsn) = std::env::var("PROOFMESH_DATABASE_URL") else {
        assert_ne!(
            std::env::var("PROOFMESH_REQUIRE_PG_TEST").as_deref(),
            Ok("1"),
            "PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL"
        );
        return None;
    };
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let schema = format!("pm_task_catalogue_{}", hex::encode(nonce));
    let admin = PgPoolHandle::connect(&PgPoolConfig::new(&dsn))
        .await
        .unwrap();
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin.pool())
        .await
        .unwrap();
    let pool = PgPoolHandle::connect(&PgPoolConfig::new(&dsn).with_schema(&schema))
        .await
        .unwrap();
    pm_data::apply_schema_migrations(
        &pool,
        &pm_data::load_schema_bundle().unwrap(),
        1_700_000_000.,
    )
    .await
    .unwrap();
    Some((pool, Cleanup { admin, schema }))
}

#[tokio::test]
async fn list_tasks_keeps_catalogue_order_and_ready_filter_after_bulk_details() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,tags,dispatch_enabled,pause_reason)
           VALUES ('t-c','Demo','True','[]','lean','other','[]',1,NULL),
                  ('t-b','Demo','True','[]','lean','other','[]',0,'catalogue_paused'),
                  ('t-a','Demo','True','[]','lean','owner','[]',1,NULL);
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t-a','root-a','OPEN','True','[]'),
                  ('t-b','root-b','OPEN','True','[]'),
                  ('t-c','root-c','VERIFIED','True','[]');
           INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,
               tried_approach,lean_error_digest,verifiable_fact,recommended_action,
               model_family,compiler_fact,compiler_digest)
           VALUES ('root-a',1,'syntax','fp','attempt','digest','fact','action','model','compiler','digest'),
                  ('root-b',1,'timeout','fp','attempt','digest','fact','action','model','compiler','digest');"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let (_, nodes, _) = repo
        .task_catalogue(1_700_000_001., &Default::default())
        .await
        .unwrap();
    assert!(nodes["t-a"][0].statement.is_empty());
    assert!(!nodes.contains_key("t-b"));
    let service = WorkbenchService::new(repo, TierConfig::default());
    let auth = AuthContext {
        member_id: Some("owner".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    };
    let overview = service
        .get_task_overview(&auth, 1_700_000_001., "t-a")
        .await
        .unwrap();
    assert_eq!(overview["nodes"][0]["statement"], "True");
    let all = service
        .list_tasks(&auth, 1_700_000_001., TaskQuery::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 3);
    let choices = service.task_switcher(&auth, 1_700_000_001.).await.unwrap();
    assert_eq!(choices.len(), all.len());
    for (choice, full) in choices.iter().zip(&all) {
        assert_eq!(
            *choice,
            serde_json::json!({"task_id": full["task_id"], "module_name": full["module_name"]})
        );
    }
    assert!(service
        .task_switcher(&AuthContext::default(), 1_700_000_001.)
        .await
        .is_err());
    assert_eq!(all[0]["task_id"], "t-a");
    assert_eq!(all[1]["task_id"], "t-b");
    assert_eq!(all[2]["task_id"], "t-c");
    assert_eq!(all[0]["solvability"]["failure_history"]["total"], 1);
    assert_eq!(
        all[0]["solvability"]["failure_history"]["latest_failure_class"],
        "syntax"
    );
    // Catalogue pause suppresses node readiness, but retains failure history.
    assert_eq!(all[1]["open_nodes"], 0);
    assert_eq!(
        all[1]["solvability"]["failure_history"]["latest_failure_class"],
        "timeout"
    );
    assert_eq!(all[2]["solvability"]["failure_history"]["total"], 0);
    assert!(all[2]["solvability"]["failure_history"]["by_class"]
        .as_object()
        .unwrap()
        .is_empty());
    assert_eq!(all[1]["catalogue_paused"], true);
    assert_eq!(all[1]["dispatch_enabled"], false);
    assert_eq!(all[1]["pause_reason"], "catalogue_paused");
    assert!(all[1]["tags"].as_array().unwrap().is_empty());
    let ready = service
        .list_tasks(
            &auth,
            1_700_000_001.,
            TaskQuery {
                ready_only: true,
                managed_only: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(ready, all[..1]);
    let managed = service
        .list_tasks(
            &auth,
            1_700_000_001.,
            TaskQuery {
                ready_only: false,
                managed_only: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(managed, all[..1]);
    cleanup.finish().await;
}

#[tokio::test]
async fn workbench_reports_only_current_node_failure_flags_for_participants() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
           VALUES ('sample','Demo','True','[]','lean'), ('other','Other','True','[]','lean');
           INSERT INTO nodes(task_id,node_id,status,statement,imports,version)
           VALUES ('sample','current','OPEN','True','[]',2),
                  ('sample','stale','OPEN','True','[]',2),
                  ('sample','clean','OPEN','True','[]',1),
                  ('sample','review','NEEDS_REPLAN','True','[]',1),
                  ('other','elsewhere','OPEN','True','[]',1);
           INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,
               tried_approach,lean_error_digest,verifiable_fact,recommended_action,
               model_family,compiler_fact,compiler_digest)
           SELECT node_id, version, 'syntax', 'private-fp', 'private-attempt', '', '', '', '', '', ''
           FROM (VALUES ('current',2), ('stale',1), ('review',1), ('review',1), ('elsewhere',1))
               AS failures(node_id,version);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let now = 1_700_000_001.;
    let withheld = repo
        .list_workbench_nodes("sample", now, false)
        .await
        .unwrap();
    let index = repo.editor_nodes("sample", now).await.unwrap();
    assert_eq!(index.len(), 4);
    for (row, (expected, _)) in index.iter().zip(&withheld) {
        assert_eq!(row.node_id, expected.node_id);
        assert_eq!(row.version, expected.version);
        assert_eq!(row.status, expected.status);
        assert!(row.statement.is_empty() && row.imports.is_empty());
    }
    assert_eq!(withheld.len(), 4);
    assert!(withheld.iter().all(|(_, flag)| flag.is_none()));

    let service = WorkbenchService::new(repo, TierConfig::default());
    let member = |role: &str| AuthContext {
        member_id: Some("member".into()),
        primary_role: Some(role.into()),
        roles: BTreeSet::from([role.to_string()]),
        ..Default::default()
    };
    for role in ["prover", "planner", "admin"] {
        let view = service
            .get_task_overview(&member(role), now, "sample")
            .await
            .unwrap();
        let nodes = view["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 4);
        for (node, (id, expected)) in nodes.iter().zip([
            ("current", true),
            ("stale", false),
            ("clean", false),
            ("review", true),
        ]) {
            assert_eq!(node["node_id"], id);
            assert_eq!(node["has_failure_history"], expected);
            assert!(node.get("negative_cache").is_none());
            assert!(node.get("count_counterexamples").is_none());
        }
        assert!(!view.to_string().contains("private-"));
    }
    assert!(matches!(
        service
            .get_task_overview(&AuthContext::default(), now, "sample")
            .await,
        Err(DomainError::Unauthorized(_))
    ));
    for auth in [
        member("trusted_verifier"),
        AuthContext {
            instance_enabled: Some(true),
            ..member("prover")
        },
    ] {
        assert!(matches!(
            service.get_task_overview(&auth, now, "sample").await,
            Err(DomainError::Forbidden(_))
        ));
    }
    cleanup.finish().await;
}

#[tokio::test]
async fn managed_only_includes_unowned_tasks_and_summary_drops_heavy_fields() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    let now = 1_700_000_050.0;
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,tags,dispatch_enabled,merged_source)
           VALUES ('t-unowned','Demo.Unowned','True','[]','lean',NULL,'[]',1,'-- big merged source'),
                  ('t-other','Demo.Other','True','[]','lean','someone-else','[]',1,'-- other source');
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           VALUES ('t-unowned','n-live','OPEN','True','[]'),
                  ('t-unowned','n-pruned','PRUNED','True','[]');
           INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,target_version,proposer_member,proposer_tier,keep_children,child_specs,glue_proof,glue_helpers,rationale,status,created_at)
           VALUES ('rp-1','t-unowned','n-live',1,'prover1','A','[]','[]','trivial','','r','PENDING',10.0);"#,
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let repo = PgRepositories::new(pool);
    let service = WorkbenchService::new(repo, TierConfig::default());
    let planner = AuthContext {
        member_id: Some("ada".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    };

    let managed = service
        .list_tasks(
            &planner,
            now,
            TaskQuery {
                managed_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let ids: Vec<&str> = managed
        .iter()
        .filter_map(|row| row["task_id"].as_str())
        .collect();
    assert_eq!(ids, vec!["t-unowned"]);

    let slim = service
        .get_task_overview_with_options(&planner, now, "t-unowned", false)
        .await
        .unwrap();
    assert!(slim.get("merged_source").is_none());
    assert_eq!(slim["pending_proposals"][0]["proposal_id"], "rp-1");
    assert_eq!(slim["pruned_nodes_count"], 1);
    let node_ids: Vec<&str> = slim["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["node_id"].as_str())
        .collect();
    assert_eq!(node_ids, vec!["n-live"]);

    let full = service
        .get_task_overview_with_options(&planner, now, "t-unowned", true)
        .await
        .unwrap();
    assert_eq!(full["merged_source"], "-- big merged source");
    assert_eq!(full["pending_proposals"].as_array().unwrap().len(), 1);
    assert_eq!(full["nodes"].as_array().unwrap().len(), 2);

    cleanup.finish().await;
}

#[tokio::test]
#[ignore = "opt-in large synthetic catalogue and editor measurements on disposable PostgreSQL"]
async fn large_read_projections() {
    let Some((pool, cleanup)) = fixture().await else {
        return;
    };
    sqlx::raw_sql(
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,tags,dispatch_enabled)
           SELECT 'task-'||i,'Demo','True','[]','lean','owner','[]',1 FROM generate_series(1,13167) i;
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           SELECT 'task-'||i,'single-'||i,'OPEN','True','[]' FROM generate_series(2,13167) i;
           INSERT INTO nodes(task_id,node_id,status,statement,imports)
           SELECT 'task-1','node-'||i,'OPEN',repeat('x',1200),'[]' FROM generate_series(1,18909) i;
           ANALYZE tasks; ANALYZE nodes;"#,
    ).execute(pool.pool()).await.unwrap();
    let service = WorkbenchService::new(PgRepositories::new(pool), TierConfig::default());
    let auth = AuthContext {
        member_id: Some("owner".into()),
        primary_role: Some("planner".into()),
        roles: BTreeSet::from(["planner".to_string()]),
        ..Default::default()
    };
    let now = 1_700_000_001.;
    for compact_first in [false, true] {
        for compact in [compact_first, !compact_first] {
            let start = std::time::Instant::now();
            let result = if compact {
                service
                    .task_tree(&auth, now, "task-1", &pm_domain::TaskTreeQuery::Editor)
                    .await
                    .unwrap()
            } else {
                service
                    .get_task_overview_with_options(&auth, now, "task-1", false)
                    .await
                    .unwrap()
            };
            let bytes = serde_json::to_vec(&result).unwrap().len();
            eprintln!(
                "editor compact={compact} bytes={bytes} elapsed={:?}",
                start.elapsed()
            );
            assert_eq!(result["nodes"].as_array().unwrap().len(), 18909);
            if compact {
                assert!(bytes < 2_500_000);
            }
        }
        for compact in [compact_first, !compact_first] {
            let start = std::time::Instant::now();
            let result = if compact {
                service.task_switcher(&auth, now).await.unwrap()
            } else {
                service
                    .list_tasks(&auth, now, TaskQuery::default())
                    .await
                    .unwrap()
            };
            let bytes = serde_json::to_vec(&result).unwrap().len();
            eprintln!(
                "catalogue compact={compact} bytes={bytes} elapsed={:?}",
                start.elapsed()
            );
            assert_eq!(result.len(), 13167);
            if compact {
                assert!(bytes < 1_000_000);
            }
        }
    }
    cleanup.finish().await;
}
