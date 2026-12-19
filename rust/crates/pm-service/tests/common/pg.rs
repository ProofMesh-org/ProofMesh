#![allow(dead_code)]

use pm_data::{PatrolRepository, PgPoolConfig, PgPoolHandle, PgRepositories};
use pm_domain::patrol::{PatrolCandidateRecord, PatrolSnapshotInput};
use std::sync::Arc;

pub struct PgTestDb {
    pub pool: PgPoolHandle,
    pub repo: Arc<PgRepositories>,
    admin: PgPoolHandle,
    schema: String,
}

impl PgTestDb {
    pub async fn open(tag: &str) -> Option<Self> {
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
        let schema = format!("pm_svc_{tag}_{}", hex::encode(nonce));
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
        let repo = Arc::new(PgRepositories::new(pool.clone()));
        Some(Self {
            pool,
            repo,
            admin,
            schema,
        })
    }

    pub async fn finish(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema))
            .execute(self.admin.pool())
            .await
            .unwrap();
        self.admin.close().await;
    }

    pub async fn seed_closeout_base(&self) {
        for task_id in ["t1", "t_hidden"] {
            sqlx::query(
                "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners,tags,merged_source) \
                 VALUES ($1,'Demo','True','[\"Mathlib\"]','lean','owner','[]','[]','') \
                 ON CONFLICT (task_id) DO NOTHING",
            )
            .bind(task_id)
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO nodes(task_id,node_id,parent_node_id,status,statement,imports) \
             VALUES ('t1','n1',NULL,'OPEN','True','[]') ON CONFLICT (node_id) DO NOTHING",
        )
        .execute(self.pool.pool())
        .await
        .unwrap();
        sqlx::query("UPDATE nodes SET version = 1 WHERE task_id = 't1'")
            .execute(self.pool.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) \
             VALUES ('t1',1,10,5) ON CONFLICT (task_id) DO NOTHING",
        )
        .execute(self.pool.pool())
        .await
        .unwrap();
    }

    pub async fn seed_patrol_snapshot(&self, snap: PatrolSnapshotInput) {
        sqlx::query("DELETE FROM nodes")
            .execute(self.pool.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM tasks")
            .execute(self.pool.pool())
            .await
            .unwrap();
        for t in snap.tasks {
            sqlx::query(
                "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version) \
                 VALUES ($1,'M',$2,'[]','lean',$3,$4,$5)",
            )
            .bind(t.task_id)
            .bind(t.frozen_statement)
            .bind(t.status)
            .bind(t.merged_source)
            .bind(t.merge_version.unwrap_or(0))
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
        for n in snap.nodes {
            let deps = serde_json::to_string(&n.depends_on).unwrap();
            let body = n.has_verified_body.then_some("body");
            let glue = n.has_glue_proof.then_some("glue");
            sqlx::query(
                "INSERT INTO nodes(node_id,task_id,parent_node_id,statement,imports,status,depends_on,verified_body,glue_proof) \
                 VALUES ($1,$2,$3,$4,'[]',$5,$6,$7,$8)",
            )
            .bind(n.node_id)
            .bind(n.task_id)
            .bind(n.parent_node_id)
            .bind(n.statement)
            .bind(n.status)
            .bind(deps)
            .bind(body)
            .bind(glue)
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
    }

    pub async fn insert_patrol_candidates(&self, records: Vec<PatrolCandidateRecord>) {
        for r in records {
            let deps = serde_json::to_string(&r.depends_on).unwrap();
            let hist = serde_json::to_string(&r.status_history).unwrap();
            let merged = r
                .merged_source
                .or_else(|| r.has_merged_source.then(|| "src".into()));
            sqlx::query(
                "INSERT INTO patrol_candidates \
                 (task_id,node_id,status_class,statement,merged_source,merge_version,depends_on, \
                  first_seen_at,last_seen_at,seen_count,status_history,review_state,review_note,reviewed_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
            )
            .bind(r.task_id)
            .bind(r.node_id)
            .bind(r.status_class)
            .bind(r.statement)
            .bind(merged)
            .bind(r.merge_version)
            .bind(deps)
            .bind(r.first_seen_at)
            .bind(r.last_seen_at)
            .bind(r.seen_count)
            .bind(hist)
            .bind(r.review_state.as_str())
            .bind(r.review_note)
            .bind(r.reviewed_at)
            .execute(self.pool.pool())
            .await
            .unwrap();
        }
    }

    pub async fn patrol_get(&self, task_id: &str, node_id: &str) -> Option<PatrolCandidateRecord> {
        self.repo
            .list_patrol_candidates()
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.task_id == task_id && c.node_id == node_id)
    }

    pub async fn patrol_len(&self) -> usize {
        self.repo.list_patrol_candidates().await.unwrap().len()
    }
}
