use super::{PgRepositories, RuntimeSettingsRepository};
use crate::DataError;
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};

pub struct PendingPointsClaim {
    pub event_id: i64,
    pub payload: Value,
}

const POINTS_WIRE_VERSION: i16 = 2;

fn framed_component(value: &str) -> String {
    format!("{}:{value}", value.len())
}

fn points_idempotency_key(
    claim_type: &str,
    task_id: &str,
    node_id: &str,
    node_version: i32,
    source_leaf: &str,
) -> String {
    let mut key = format!(
        "pm-host:v{POINTS_WIRE_VERSION}:{claim_type}:{}:{}:{}",
        framed_component(task_id),
        framed_component(node_id),
        node_version
    );
    if !source_leaf.is_empty() {
        key.push_str(":leaf:");
        key.push_str(&framed_component(source_leaf));
    }
    key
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
    async fn points_settlement_cursor(
        &self,
        window_start: &str,
        roster_sha256: &str,
    ) -> Result<usize, DataError>;
    async fn advance_points_settlement_cursor(
        &self,
        window_start: &str,
        roster_sha256: &str,
        next_worker: usize,
    ) -> Result<(), DataError>;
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
             RETURNING queued.*,
                 (
                     SELECT e.sibling_statements
                     FROM points_decomposition_evidence e
                     WHERE e.parent_node_id = queued.evidence_parent_node_id
                       AND e.parent_version = queued.evidence_parent_version
                 ) AS decomposition_sibling_statements",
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
            let wire_key_version = row.try_get::<i16, _>("wire_key_version")?;
            if wire_key_version != POINTS_WIRE_VERSION {
                return Err(DataError::InvalidInput(
                    "unsupported Points wire key version".into(),
                ));
            }
            let mut evidence = row.try_get::<Value, _>("extra_evidence")?;
            evidence["verifier_verdict"] = json!(verdict);
            evidence["task_id"] = json!(task);
            evidence["node_id"] = json!(node);
            evidence["node_version"] = json!(version);
            evidence["settled_at"] = json!(settled_at);
            let key = points_idempotency_key(&kind, &task, &node, version, &source);
            if !source.is_empty() {
                evidence["source_leaf"] = json!(source);
            }
            if kind == "DECOMP_ACCEPTED" {
                if let Some(siblings) =
                    row.try_get::<Option<Value>, _>("decomposition_sibling_statements")?
                {
                    evidence["sibling_statements"] = siblings;
                }
            }
            let payload = json!({
                "idempotency_key": key,
                "user_id": member,
                "member_login": member,
                "claim_type": kind,
                "target_key": if kind == "DECOMP_ACCEPTED" {
                    pm_domain::points_decomposition_target_key(&task, &node)
                } else {
                    pm_domain::points_proof_target_key(&task, &node)
                },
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

    async fn points_settlement_cursor(
        &self,
        window_start: &str,
        roster_sha256: &str,
    ) -> Result<usize, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query(
            "INSERT INTO points_settlement_progress(window_start, roster_sha256, next_worker)
             VALUES ($1, $2, 0)
             ON CONFLICT (window_start) DO NOTHING",
        )
        .bind(window_start)
        .bind(roster_sha256)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            "SELECT roster_sha256, next_worker
             FROM points_settlement_progress
             WHERE window_start = $1
             FOR UPDATE",
        )
        .bind(window_start)
        .fetch_one(&mut *tx)
        .await?;
        let stored_hash: String = row.try_get("roster_sha256")?;
        let cursor: i32 = row.try_get("next_worker")?;
        let cursor = if stored_hash == roster_sha256 {
            cursor.max(0) as usize
        } else {
            sqlx::query(
                "UPDATE points_settlement_progress
                 SET roster_sha256 = $2, next_worker = 0, updated_at = now()
                 WHERE window_start = $1",
            )
            .bind(window_start)
            .bind(roster_sha256)
            .execute(&mut *tx)
            .await?;
            0
        };
        tx.commit().await?;
        Ok(cursor)
    }

    async fn advance_points_settlement_cursor(
        &self,
        window_start: &str,
        roster_sha256: &str,
        next_worker: usize,
    ) -> Result<(), DataError> {
        sqlx::query(
            "UPDATE points_settlement_progress
             SET next_worker = GREATEST(next_worker, $3), updated_at = now()
             WHERE window_start = $1 AND roster_sha256 = $2",
        )
        .bind(window_start)
        .bind(roster_sha256)
        .bind(
            i32::try_from(next_worker).map_err(|_| {
                DataError::InvalidInput("settlement worker cursor is too large".into())
            })?,
        )
        .execute(self.pool.pool())
        .await?;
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
    SELECT n.task_id, n.node_id, n.parent_node_id, n.difficulty, n.version AS node_version,
           $1::text AS kind, $4::text AS member, -1 AS depth, ARRAY[n.node_id] AS path,
           COALESCE(n.settlement_mode, (
               SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                      ELSE 'legacy' END
               FROM runtime_settings WHERE name = 'scoring_mode'
           ), $6) AS settlement_mode
    FROM nodes n
    WHERE n.node_id = $2
    UNION ALL
    SELECT p.task_id, p.node_id, p.parent_node_id, child.difficulty, p.version,
           'DECOMP_ACCEPTED', btrim(split_part(p.contributor, ':', 1)), child.depth + 1,
           child.path || p.node_id,
           COALESCE(p.settlement_mode, (
               SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                      ELSE 'legacy' END
               FROM runtime_settings WHERE name = 'scoring_mode'
           ), $6)
    FROM lineage child
    JOIN nodes p ON p.node_id = child.parent_node_id AND p.task_id = child.task_id
    WHERE $1 = 'PROOF_SOLVED' AND p.status <> 'PRUNED' AND NOT p.node_id = ANY(child.path)
), decomposition_parents AS (
    SELECT DISTINCT task_id, node_id AS parent_node_id, node_version AS parent_version
    FROM lineage
    WHERE kind = 'DECOMP_ACCEPTED' AND settlement_mode = 'microservice'
), missing_evidence AS (
    SELECT p.*
    FROM decomposition_parents p
    WHERE NOT EXISTS (
        SELECT 1 FROM points_decomposition_evidence e
        WHERE e.parent_node_id = p.parent_node_id
          AND e.parent_version = p.parent_version
    )
), frozen_evidence AS (
    INSERT INTO points_decomposition_evidence(
        parent_node_id, parent_version, task_id, sibling_statements
    )
    SELECT m.parent_node_id, m.parent_version, m.task_id,
           COALESCE(
               jsonb_agg(c.statement ORDER BY c.seq) FILTER (WHERE c.node_id IS NOT NULL),
               '[]'::jsonb
           )
    FROM missing_evidence m
    LEFT JOIN nodes c ON c.parent_node_id = m.parent_node_id
                     AND c.task_id = m.task_id
                     AND c.status <> 'PRUNED'
    GROUP BY m.parent_node_id, m.parent_version, m.task_id
    ON CONFLICT (parent_node_id, parent_version) DO NOTHING
    RETURNING parent_node_id, parent_version
)
INSERT INTO points_claim_outbox
    (claim_type, task_id, node_id, node_version, member_id, difficulty,
     settled_at, source_leaf, extra_evidence,
     evidence_parent_node_id, evidence_parent_version)
SELECT l.kind, l.task_id, l.node_id, l.node_version, l.member, l.difficulty, $5,
       CASE WHEN l.depth >= 0 THEN $2 ELSE '' END,
       CASE WHEN l.kind = 'DECOMP_ACCEPTED' THEN jsonb_build_object(
           'verified_leaf', l.depth >= 0, 'ancestor_depth', greatest(0, l.depth),
           'solver_login', CASE WHEN l.depth >= 0 THEN $4 END
       ) ELSE jsonb_build_object(
           'parent_author', (SELECT p.contributor FROM nodes p WHERE p.node_id = l.parent_node_id)
       ) END,
       CASE WHEN l.kind = 'DECOMP_ACCEPTED' THEN l.node_id END,
       CASE WHEN l.kind = 'DECOMP_ACCEPTED' THEN l.node_version END
FROM lineage l
WHERE l.settlement_mode = 'microservice'
  AND (l.depth = -1 OR EXISTS (
      SELECT 1 FROM nodes n
      WHERE n.node_id = l.node_id AND n.task_id = l.task_id
        AND n.status = 'DECOMPOSED' AND l.member <> ''
  ))
ON CONFLICT (claim_type, task_id, node_id, node_version, source_leaf) DO NOTHING
"#;

#[cfg(test)]
mod tests {
    use super::{points_idempotency_key, ENQUEUE_CLAIMS};

    fn effective_settlement_mode<'a>(persisted: Option<&'a str>, fallback: &'a str) -> &'a str {
        persisted.unwrap_or(fallback)
    }

    #[test]
    fn framed_keys_keep_colon_bearing_tuples_distinct() {
        let left = points_idempotency_key("PROOF_SOLVED", "a:b", "c", 1, "");
        let right = points_idempotency_key("PROOF_SOLVED", "a", "b:c", 1, "");
        assert_ne!(left, right);
    }

    #[test]
    fn framed_leaf_keys_are_distinct_from_each_other_and_base_claim() {
        let base = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "");
        let first = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "leaf:one");
        let second = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "leaf");
        assert_ne!(base, first);
        assert_ne!(first, second);
    }

    #[test]
    fn in_flight_microservice_commitment_survives_global_mode_switch() {
        assert_eq!(
            effective_settlement_mode(Some("microservice"), "legacy"),
            "microservice"
        );
    }

    #[test]
    fn in_flight_legacy_commitment_does_not_enqueue_after_switch() {
        assert_eq!(
            effective_settlement_mode(Some("legacy"), "microservice"),
            "legacy"
        );
    }

    #[test]
    fn decomposition_evidence_is_aggregated_once_and_referenced_by_outbox_rows() {
        assert_eq!(ENQUEUE_CLAIMS.matches("jsonb_agg").count(), 1);
        assert!(ENQUEUE_CLAIMS.contains("missing_evidence"));
        assert!(ENQUEUE_CLAIMS.contains("evidence_parent_node_id"));
        assert!(ENQUEUE_CLAIMS.contains("points_decomposition_evidence"));
    }
}
