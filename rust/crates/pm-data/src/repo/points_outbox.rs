use super::{PgRepositories, RuntimeSettingsRepository};
use crate::DataError;
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};

pub struct PendingPointsClaim {
    pub event_id: i64,
    pub payload: Value,
}

#[async_trait]
pub trait PointsRepository: RuntimeSettingsRepository {
    async fn points_runtime_setting(
        &self,
    ) -> Result<Option<pm_domain::RuntimeSettingRecord>, DataError>;
    async fn point_quote_targets(
        &self,
        keys: &[(String, String)],
        now: f64,
        lease_confirmed: bool,
    ) -> Result<Vec<Value>, DataError>;
    async fn points_proof_reward(
        &self,
        node: &str,
        version: i32,
        member: &str,
    ) -> Result<Option<Value>, DataError>;
    async fn next_points_claim(&self) -> Result<Option<PendingPointsClaim>, DataError>;
    async fn complete_points_claim(&self, event_id: i64, decision: &Value)
        -> Result<(), DataError>;
}

#[async_trait]
impl PointsRepository for PgRepositories {
    async fn point_quote_targets(
        &self,
        keys: &[(String, String)],
        now: f64,
        lease_confirmed: bool,
    ) -> Result<Vec<Value>, DataError> {
        PgRepositories::point_quote_targets(self, keys, now, lease_confirmed).await
    }

    async fn points_runtime_setting(
        &self,
    ) -> Result<Option<pm_domain::RuntimeSettingRecord>, DataError> {
        let row = sqlx::query(
            "SELECT name, value, version FROM runtime_settings WHERE name = 'scoring_mode'",
        )
        .fetch_optional(self.pool.pool())
        .await?;
        row.map(|row| {
            Ok(pm_domain::RuntimeSettingRecord {
                name: row.try_get("name")?,
                value_json: row.try_get("value")?,
                version: row.try_get("version")?,
            })
        })
        .transpose()
    }

    async fn points_proof_reward(
        &self,
        node: &str,
        version: i32,
        member: &str,
    ) -> Result<Option<Value>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let decision: Option<Option<Value>> = sqlx::query_scalar(
            "SELECT decision FROM points_claim_outbox
             WHERE claim_type = 'PROOF_SOLVED' AND node_id = $1
               AND task_id = (SELECT task_id FROM nodes WHERE node_id = $1)
               AND node_version = $2 AND member_id = $3 AND delivered_at IS NOT NULL",
        )
        .bind(node)
        .bind(version)
        .bind(member)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(decision.flatten())
    }

    /// Lease at most one event per call. Commit before making the HTTP request.
    async fn next_points_claim(&self) -> Result<Option<PendingPointsClaim>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = sqlx::query(
            "WITH pending AS (
                SELECT event_id FROM points_claim_outbox
                WHERE delivered_at IS NULL AND retry_at <= now()
                ORDER BY retry_at, event_id
                FOR UPDATE SKIP LOCKED LIMIT 1
             )
             UPDATE points_claim_outbox AS queued
             SET attempts = attempts + 1,
                 retry_at = now() + make_interval(secs => LEAST(300, 1 << LEAST(attempts + 1, 9)))
             FROM pending WHERE queued.event_id = pending.event_id
             RETURNING queued.*",
        )
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        row.map(|row| {
            let event_id = row.try_get::<i64, _>("event_id")?;
            let kind = row.try_get::<String, _>("claim_type")?;
            let task = row.try_get::<String, _>("task_id")?;
            let node = row.try_get::<String, _>("node_id")?;
            let version = row.try_get::<i32, _>("node_version")?;
            let member = row.try_get::<String, _>("member_id")?;
            let difficulty = row.try_get::<String, _>("difficulty")?;
            let settled_at = row.try_get::<f64, _>("settled_at")?;
            let verdict = if kind == "PROOF_SOLVED" {
                "VERIFIED"
            } else {
                "ACCEPTED"
            };
            let source = row.try_get::<String, _>("source_leaf")?;
            let mut evidence = row.try_get::<Value, _>("extra_evidence")?;
            evidence["verifier_verdict"] = json!(verdict);
            evidence["task_id"] = json!(task);
            evidence["node_id"] = json!(node);
            evidence["node_version"] = json!(version);
            evidence["settled_at"] = json!(settled_at);
            let mut key = format!("pm-host:{kind}:{task}:{node}:{version}");
            if !source.is_empty() {
                evidence["source_leaf"] = json!(source);
                key.push_str(&format!(":leaf:{source}"));
            }
            let payload = json!({
                "idempotency_key": key,
                "user_id": member,
                "member_login": member,
                "claim_type": kind,
                "target_key": format!("node:{task}:{node}"),
                "difficulty": difficulty,
                "evidence": evidence
            });
            Ok(PendingPointsClaim { event_id, payload })
        })
        .transpose()
    }

    async fn complete_points_claim(
        &self,
        event_id: i64,
        decision: &Value,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query("UPDATE points_claim_outbox SET delivered_at = now(), decision = $2 WHERE event_id = $1 AND delivered_at IS NULL")
            .bind(event_id)
            .bind(decision)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}

impl PgRepositories {
    pub(super) async fn enqueue_points_claim(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        claim_type: &str,
        node_id: &str,
        node_version: i32,
        member_id: &str,
        settled_at: f64,
    ) -> Result<(), DataError> {
        let Some(startup_mode) = self.points_startup_mode else {
            return Ok(());
        };
        sqlx::query(ENQUEUE_CLAIMS)
            .bind(claim_type)
            .bind(node_id)
            .bind(node_version)
            .bind(member_id)
            .bind(settled_at)
            .bind(startup_mode)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

// Freeze the lineage and sibling statements at the same snapshot as the terminal
// write. Never include proof bodies or call an external service in this transaction.
const ENQUEUE_CLAIMS: &str = r#"
WITH RECURSIVE lineage AS (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.difficulty, $1::text AS kind,
           $4::text AS member, -1 AS depth, ARRAY[n.node_id] AS path
    FROM nodes n
    WHERE n.node_id = $2 AND COALESCE((
        SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                    WHEN 'null' THEN NULL ELSE 'legacy' END
        FROM runtime_settings WHERE name = 'scoring_mode'
    ), $6) = 'microservice'
    UNION ALL
    SELECT p.task_id, p.node_id, p.parent_node_id, child.difficulty, 'DECOMP_ACCEPTED',
           btrim(split_part(p.contributor, ':', 1)), child.depth + 1, child.path || p.node_id
    FROM lineage child
    JOIN nodes p ON p.node_id = child.parent_node_id AND p.task_id = child.task_id
    WHERE $1 = 'PROOF_SOLVED' AND p.status <> 'PRUNED' AND NOT p.node_id = ANY(child.path)
)
INSERT INTO points_claim_outbox
    (claim_type, task_id, node_id, node_version, member_id, difficulty,
     settled_at, source_leaf, extra_evidence)
SELECT l.kind, l.task_id, l.node_id, $3, l.member, l.difficulty, $5,
       CASE WHEN l.depth >= 0 THEN $2 ELSE '' END,
       CASE WHEN l.kind = 'DECOMP_ACCEPTED' THEN jsonb_build_object(
           'sibling_statements', (SELECT jsonb_agg(c.statement ORDER BY c.seq)
                                  FROM nodes c WHERE c.parent_node_id = l.node_id
                                  AND c.task_id = l.task_id AND c.status <> 'PRUNED'),
           'verified_leaf', l.depth >= 0, 'ancestor_depth', greatest(0, l.depth),
           'solver_login', CASE WHEN l.depth >= 0 THEN $4 END
       ) ELSE jsonb_build_object(
           'parent_author', (SELECT p.contributor FROM nodes p WHERE p.node_id = l.parent_node_id)
       ) END
FROM lineage l JOIN nodes n ON n.node_id = l.node_id
WHERE l.depth = -1 OR (n.status = 'DECOMPOSED' AND l.member <> '')
ORDER BY l.depth
ON CONFLICT (claim_type, task_id, node_id, node_version, source_leaf) DO NOTHING
"#;
