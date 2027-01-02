use super::{PgRepositories, PointConfirmedLeaseQuoteTarget, RuntimeSettingsRepository};
use crate::DataError;
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};

pub struct PendingPointsClaim {
    pub event_id: i64,
    pub attempts: i32,
    pub payload: Value,
}

const LEGACY_WIRE_VERSION: i16 = 2;
const SPLIT_WIRE_VERSION: i16 = 3;

fn framed_component(value: &str) -> String {
    format!("{}:{value}", value.len())
}

fn points_idempotency_key(
    claim_type: &str,
    task_id: &str,
    node_id: &str,
    node_version: i32,
    source_leaf: &str,
    wire_version: i16,
) -> String {
    let mut key = format!(
        "pm-host:v{wire_version}:{claim_type}:{}:{}:{}",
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
    ) -> Result<Vec<Value>, DataError>;
    async fn point_confirmed_lease_quote_target(
        &self,
        task_id: &str,
        node_id: &str,
        lease_epoch: i32,
        member_id: &str,
        now: f64,
    ) -> Result<Option<PointConfirmedLeaseQuoteTarget>, DataError>;
    async fn points_proof_reward(
        &self,
        node: &str,
        version: i32,
        member: &str,
    ) -> Result<Option<Value>, DataError>;
    async fn next_points_claim(&self) -> Result<Option<PendingPointsClaim>, DataError>;
    async fn park_rejected_points_claim(
        &self,
        event_id: i64,
        attempts: i32,
    ) -> Result<(), DataError>;
    async fn complete_points_claim(&self, event_id: i64, decision: &Value)
        -> Result<(), DataError>;
    async fn defer_points_claim(
        &self,
        event_id: i64,
        attempts: i32,
        retry_after_secs: u64,
    ) -> Result<(), DataError>;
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
    ) -> Result<Vec<Value>, DataError> {
        PgRepositories::point_quote_targets(self, keys, now).await
    }

    async fn point_confirmed_lease_quote_target(
        &self,
        task_id: &str,
        node_id: &str,
        lease_epoch: i32,
        member_id: &str,
        now: f64,
    ) -> Result<Option<PointConfirmedLeaseQuoteTarget>, DataError> {
        PgRepositories::point_confirmed_lease_quote_target(
            self,
            task_id,
            node_id,
            lease_epoch,
            member_id,
            now,
        )
        .await
    }

    async fn points_runtime_setting(
        &self,
    ) -> Result<Option<pm_domain::RuntimeSettingRecord>, DataError> {
        let row = sqlx::query(
            "SELECT name, value, version FROM runtime_settings WHERE name = 'scoring_mode'",
        )
        .fetch_optional(self.pool.reader_pool())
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
        // Bound quarantine work even if many historical payloads are malformed.
        let mut row = None;
        for _ in 0..16 {
            let mut tx = self.pool.begin_read_write().await?;
            let candidate = sqlx::query(
                "WITH pending AS (
                SELECT q.event_id, jsonb_typeof(q.extra_evidence) <> 'object' AS park
                FROM points_claim_outbox q
                WHERE q.delivered_at IS NULL AND q.parked_at IS NULL AND q.retry_at <= now()
                  -- Never overtake a leased or parked dependency. Only pairs
                  -- of independent legacy claims retain unordered delivery.
                  AND NOT EXISTS (
                      SELECT 1 FROM points_claim_outbox prior
                      WHERE prior.task_id=q.task_id AND prior.event_id<q.event_id
                        AND prior.delivered_at IS NULL
                        AND (q.claim_type='SPLIT_INVALIDATED' OR q.extra_evidence ? 'subtree_path'
                             OR prior.claim_type='SPLIT_INVALIDATED' OR prior.extra_evidence ? 'subtree_path'
                             OR q.wire_key_version=3 OR prior.wire_key_version=3
                             OR jsonb_typeof(prior.extra_evidence)<>'object')
                  )
                ORDER BY q.retry_at, q.event_id
                FOR UPDATE OF q SKIP LOCKED LIMIT 1
             )
             UPDATE points_claim_outbox AS queued
             SET parked_at = CASE WHEN pending.park THEN now() END,
                 attempts = CASE WHEN pending.park THEN attempts
                                 ELSE least(attempts::bigint + 1, 2147483647)::int END,
                 retry_at = CASE WHEN pending.park THEN 'infinity'::timestamptz
                     ELSE now() + make_interval(secs => LEAST(300, 1 << (LEAST(attempts, 8) + 1))) END
             FROM pending WHERE queued.event_id = pending.event_id
             RETURNING queued.*, pending.park,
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
            let Some(candidate) = candidate else { break };
            if !candidate.try_get::<bool, _>("park")? {
                row = Some(candidate);
                break;
            }
            tracing::warn!(
                event_id = candidate.try_get::<i64, _>("event_id")?,
                attempts = candidate.try_get::<i32, _>("attempts")?,
                "points claim parked: invalid local evidence"
            );
        }
        row.map(|row| {
            let event_id = row.try_get::<i64, _>("event_id")?;
            let attempts = row.try_get::<i32, _>("attempts")?;
            // Lease count includes crashes, timeouts and outages. It cannot
            // tell us whether the remote ledger received this claim.
            if attempts >= 8 && (attempts as u32).is_power_of_two() {
                tracing::warn!(
                    event_id,
                    attempts,
                    "points claim still awaiting confirmation"
                );
            }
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
            if !matches!(wire_key_version, LEGACY_WIRE_VERSION | SPLIT_WIRE_VERSION) {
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
            let mut key =
                points_idempotency_key(&kind, &task, &node, version, &source, wire_key_version);
            if kind == "SPLIT_INVALIDATED" {
                if wire_key_version == SPLIT_WIRE_VERSION {
                    key.push(':');
                    key.push_str(row.try_get::<&str, _>("event_phase")?);
                }
                return Ok(PendingPointsClaim {
                    event_id,
                    attempts,
                    payload: json!({
                        "claim_type": kind, "idempotency_key": key,
                        "user_id": member, "member_login": member,
                        "task_id": task, "node_id": node, "node_version": version,
                        "reason": evidence["reason"],
                        "root_budget_difficulty": evidence["root_budget_difficulty"],
                    }),
                });
            }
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
            Ok(PendingPointsClaim {
                event_id,
                attempts,
                payload,
            })
        })
        .transpose()
    }

    async fn park_rejected_points_claim(
        &self,
        event_id: i64,
        attempts: i32,
    ) -> Result<(), DataError> {
        // A late rejection must not supersede a newer lease or a receipt.
        let parked = sqlx::query(
            "UPDATE points_claim_outbox SET parked_at=now(), retry_at='infinity'::timestamptz
             WHERE event_id=$1 AND attempts=$2 AND delivered_at IS NULL AND parked_at IS NULL",
        )
        .bind(event_id)
        .bind(attempts)
        .execute(self.pool.pool())
        .await?;
        if parked.rows_affected() == 1 {
            tracing::warn!(event_id, attempts, "points claim parked: HTTP 422");
        }
        Ok(())
    }

    async fn complete_points_claim(
        &self,
        event_id: i64,
        decision: &Value,
    ) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let penalty = decision["low_quality_split_penalty"]
            .as_i64()
            .filter(|count| *count >= 0);
        sqlx::query(
            "WITH completed AS (
                UPDATE points_claim_outbox SET delivered_at=now(), decision=$2, parked_at=NULL
                WHERE event_id=$1 AND delivered_at IS NULL
                RETURNING member_id, claim_type, event_phase, wire_key_version
             )
             INSERT INTO points_split_penalties AS stored (member_id, low_quality_split_penalty)
             SELECT lower(member_id), $3 FROM completed
             WHERE claim_type='SPLIT_INVALIDATED' AND event_phase='TAUTOLOGICAL_SPLIT'
               AND wire_key_version=3 AND $3::bigint IS NOT NULL
             ON CONFLICT (member_id) DO UPDATE
             SET low_quality_split_penalty=greatest(stored.low_quality_split_penalty,
                                                   excluded.low_quality_split_penalty)",
        )
        .bind(event_id)
        .bind(decision)
        .bind(penalty)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn defer_points_claim(
        &self,
        event_id: i64,
        attempts: i32,
        retry_after_secs: u64,
    ) -> Result<(), DataError> {
        let clamped_secs = retry_after_secs.clamp(5, 300) as f64;
        let mut tx = self.pool.begin_read_write().await?;
        sqlx::query(
            "UPDATE points_claim_outbox
             SET retry_at = GREATEST(retry_at, now() + make_interval(secs => $3))
             WHERE event_id = $1
               AND attempts = $2
               AND delivered_at IS NULL
               AND parked_at IS NULL
               AND retry_at < now() + make_interval(secs => $3)",
        )
        .bind(event_id)
        .bind(attempts)
        .bind(clamped_secs)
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
        member_id: &str,
        settled_at: f64,
    ) -> Result<(), DataError> {
        let Some(startup_mode) = self.points_startup_mode else {
            return Ok(());
        };
        if !subtree_policy(tx).await? {
            sqlx::query(ENQUEUE_CLAIMS)
                .bind(claim_type)
                .bind(node_id)
                .bind(member_id)
                .bind(settled_at)
                .bind(startup_mode)
                .execute(&mut **tx)
                .await?;
        } else if claim_type == "DECOMP_ACCEPTED" {
            // This records the split identity and sibling statements only.
            // It must not result in an HTTP claim before FULL verification.
            freeze_split(tx, node_id, Some(member_id), startup_mode).await?;
        } else if claim_type == "PROOF_SOLVED" {
            sqlx::query(ENQUEUE_PROOF)
                .bind(node_id)
                .bind(member_id)
                .bind(settled_at)
                .bind(startup_mode)
                .execute(&mut **tx)
                .await
                .map_err(budget_error)?;
        } else {
            return Err(DataError::InvalidInput("unknown Points claim".into()));
        }
        Ok(())
    }

    /// Called only in the transaction writing a fresh successful FULL receipt.
    pub(super) async fn enqueue_merged_splits(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        task_id: &str,
    ) -> Result<(), DataError> {
        if self.points_startup_mode.is_some() && subtree_policy(tx).await? {
            sqlx::query(ENQUEUE_MERGED_SPLITS)
                .bind(task_id)
                .execute(&mut **tx)
                .await
                .map_err(budget_error)?;
        }
        Ok(())
    }
}

async fn subtree_policy(tx: &mut Transaction<'_, Postgres>) -> Result<bool, DataError> {
    Ok(sqlx::query_scalar::<_, bool>(
        "SELECT enabled FROM points_subtree_policy WHERE singleton FOR SHARE",
    )
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(false))
}

// Freeze the lineage and sibling statements at the same snapshot as the terminal
// write. Never include proof bodies or call an external service in this transaction.
const ENQUEUE_CLAIMS: &str = r#"
WITH RECURSIVE lineage AS (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.difficulty, n.version AS node_version,
           $1::text AS kind, $3::text AS member, -1 AS depth, ARRAY[n.node_id] AS path,
           COALESCE(n.settlement_mode, (
               SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                      WHEN '"legacy"' THEN 'legacy'
                                      ELSE NULL END
               FROM runtime_settings WHERE name = 'scoring_mode'
           ), $5) AS settlement_mode
    FROM nodes n
    WHERE n.node_id = $2
    UNION ALL
    SELECT p.task_id, p.node_id, p.parent_node_id, child.difficulty, p.version,
           'DECOMP_ACCEPTED', btrim(split_part(p.contributor, ':', 1)), child.depth + 1,
           child.path || p.node_id,
           COALESCE(p.settlement_mode, (
               SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                      WHEN '"legacy"' THEN 'legacy'
                                      ELSE NULL END
               FROM runtime_settings WHERE name = 'scoring_mode'
           ), $5)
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
    ORDER BY m.parent_node_id, m.parent_version
    ON CONFLICT (parent_node_id, parent_version) DO NOTHING
    RETURNING parent_node_id, parent_version
)
INSERT INTO points_claim_outbox
    (claim_type, task_id, node_id, node_version, member_id, difficulty,
     settled_at, source_leaf, extra_evidence,
     evidence_parent_node_id, evidence_parent_version)
SELECT l.kind, l.task_id, l.node_id, l.node_version, l.member, l.difficulty, $4,
       CASE WHEN l.depth >= 0 THEN $2 ELSE '' END,
       CASE WHEN l.kind = 'DECOMP_ACCEPTED' THEN jsonb_build_object(
           'verified_leaf', l.depth >= 0, 'ancestor_depth', greatest(0, l.depth),
           'solver_login', CASE WHEN l.depth >= 0 THEN $3 END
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
ORDER BY l.node_id, l.node_version, CASE WHEN l.depth >= 0 THEN $2 ELSE '' END, l.kind
ON CONFLICT ON CONSTRAINT points_outbox_event_identity DO NOTHING
"#;

fn budget_error(error: sqlx::Error) -> DataError {
    if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("PM001") {
        return DataError::Conflict(
            "Points frozen root budget missing; reconcile before retrying".into(),
        );
    }
    DataError::from(error)
}

// The caller has locked the task. Both planner and member splits require
// exactly one live root. The aggregate never selects from ambiguous roots:
// neither write is eligible unless root_count = 1.
const FREEZE_SPLIT: &str = r#"
WITH candidate AS MATERIALIZED (
    SELECT n.task_id, n.node_id, n.version, roots.root_count, roots.difficulty,
           points_frozen_difficulty(n.task_id) AS frozen
    FROM nodes n
    CROSS JOIN LATERAL (
        SELECT count(*) AS root_count, min(r.difficulty) AS difficulty
        FROM nodes r WHERE r.task_id=n.task_id AND r.parent_node_id IS NULL
          AND r.status<>'PRUNED'
    ) roots
    WHERE n.node_id=$1 AND n.status='DECOMPOSED'
      AND COALESCE(n.settlement_mode, (
          SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                  WHEN '"legacy"' THEN 'legacy' END
          FROM runtime_settings WHERE name='scoring_mode'
      ), $3)='microservice'
), budget AS (
    INSERT INTO points_root_budgets(task_id, difficulty)
    SELECT task_id, difficulty FROM candidate WHERE root_count=1 AND frozen IS NULL
    ON CONFLICT (task_id) DO NOTHING
    RETURNING task_id
), enrollment AS (
    INSERT INTO points_budget_enrollments(task_id)
    SELECT task_id FROM budget
    ON CONFLICT (task_id) DO NOTHING
), enrolled AS (
    INSERT INTO points_decomposition_evidence(
        parent_node_id, parent_version, task_id, sibling_statements, split_member_id
    )
    SELECT n.node_id, n.version, n.task_id, COALESCE((
        SELECT jsonb_agg(c.statement ORDER BY c.seq)
        FROM nodes c WHERE c.parent_node_id=n.node_id AND c.task_id=n.task_id
        AND c.status<>'PRUNED'
    ), '[]'::jsonb), $2
    FROM candidate n WHERE n.root_count=1 AND $2::text IS NOT NULL
    ON CONFLICT (parent_node_id, parent_version) DO NOTHING
    RETURNING parent_node_id
)
SELECT root_count, $2::text IS NULL OR EXISTS (SELECT 1 FROM enrolled) OR EXISTS (
    SELECT 1 FROM points_decomposition_evidence e
    WHERE e.task_id=n.task_id AND e.parent_node_id=n.node_id
      AND e.parent_version=n.version AND e.split_member_id=$2
)
FROM candidate n
"#;

async fn freeze_split(
    tx: &mut Transaction<'_, Postgres>,
    node_id: &str,
    member_id: Option<&str>,
    mode: &str,
) -> Result<(), DataError> {
    let result: Option<(i64, bool)> = sqlx::query_as(FREEZE_SPLIT)
        .bind(node_id)
        .bind(member_id)
        .bind(mode)
        .fetch_optional(&mut **tx)
        .await
        .map_err(budget_error)?;
    match result {
        None | Some((1, true)) => Ok(()),
        Some((1, false)) => Err(DataError::Conflict(
            "Points split owner conflicts with frozen evidence".into(),
        )),
        Some(_) => Err(DataError::Conflict(
            "Points split requires exactly one live task root".into(),
        )),
    }
}

/// A planner may introduce the first split without a member claim. Freeze
/// the same cap without inventing an author or a dividend for this action.
pub(super) async fn freeze_replan_root(
    repo: &PgRepositories,
    tx: &mut Transaction<'_, Postgres>,
    node_id: &str,
) -> Result<(), pm_domain::DomainError> {
    let Some(mode) = repo.points_startup_mode else {
        return Ok(());
    };
    if !subtree_policy(tx).await.map_err(DataError::into_domain)? {
        return Ok(());
    }
    freeze_split(tx, node_id, None, mode)
        .await
        .map_err(DataError::into_domain)
}

/// The caller holds the ordered subtree and task locks. Invalidate the old
/// generation before any version bump, prune or attribution reset.
pub(super) async fn invalidate_replanned_splits(
    tx: &mut sqlx::PgConnection,
    scope: &[String],
) -> Result<(), pm_domain::DomainError> {
    sqlx::query(
        "SELECT points_invalidate_split(task_id, node_id, version, 'REPLAN')
         FROM nodes WHERE node_id=ANY($1)
           AND status IN ('DECOMPOSED','NEEDS_REPLAN') AND glue_proof IS NOT NULL
         ORDER BY node_id",
    )
    .bind(scope)
    .execute(tx)
    .await
    .map_err(budget_error)
    .map_err(DataError::into_domain)?;
    Ok(())
}

// Follow ownership edges only. A DAG reuse edge cannot mint another proof
// budget. Child counts include the unresolved siblings, not just winners.
const ENQUEUE_PROOF: &str = r#"
WITH RECURSIVE lineage AS (
    SELECT n.task_id, n.node_id, n.parent_node_id, n.difficulty, n.version,
           ARRAY[n.node_id] AS path
    FROM nodes n
    WHERE n.node_id=$1 AND n.status='VERIFIED'
    AND COALESCE(n.settlement_mode, (
        SELECT CASE btrim(value) WHEN '"microservice"' THEN 'microservice'
                                WHEN '"legacy"' THEN 'legacy' END
        FROM runtime_settings WHERE name='scoring_mode'
    ), $4)='microservice'
    UNION ALL
    SELECT p.task_id, p.node_id, p.parent_node_id, p.difficulty, p.version,
           c.path || p.node_id
    FROM lineage c
    JOIN nodes p ON p.node_id=c.parent_node_id AND p.task_id=c.task_id
    WHERE p.status <> 'PRUNED' AND NOT p.node_id=ANY(c.path)
)
INSERT INTO points_claim_outbox(
    claim_type, task_id, node_id, node_version, member_id, difficulty,
    settled_at, extra_evidence
)
SELECT 'PROOF_SOLVED', n.task_id, n.node_id, n.version, $2, n.difficulty, $3,
    jsonb_strip_nulls(jsonb_build_object(
        'root_budget_difficulty', points_frozen_difficulty(n.task_id)
    )) ||
    jsonb_build_object(
        'parent_author', (SELECT contributor FROM nodes WHERE node_id=n.parent_node_id),
        'subtree_path', (SELECT jsonb_agg(jsonb_build_object(
            'node_id', l.node_id, 'difficulty', l.difficulty,
            'child_count', (SELECT count(*) FROM nodes c WHERE c.task_id=l.task_id
                AND c.parent_node_id=l.node_id AND c.status<>'PRUNED')
        ) ORDER BY cardinality(l.path) DESC) FROM lineage l)
    )
FROM lineage n WHERE n.node_id=$1 AND EXISTS (
    SELECT 1 FROM lineage WHERE parent_node_id IS NULL
)
ON CONFLICT ON CONSTRAINT points_outbox_event_identity DO NOTHING
"#;

// The ownership tree alone determines child_count. A pure shared-edge
// split has no owned child or proof leaf and earns no separate dividend.
const ENQUEUE_MERGED_SPLITS: &str = r#"
WITH RECURSIVE budget AS MATERIALIZED (
    SELECT points_frozen_difficulty($1) AS difficulty
), live AS (
    SELECT node_id, parent_node_id, status, difficulty, version,
           nullif(btrim(split_part(contributor, ':', 1)), '') AS member,
           count(*) OVER (PARTITION BY parent_node_id) AS siblings
    FROM nodes WHERE task_id=$1 AND status <> 'PRUNED'
), tree AS (
    SELECT n.node_id, n.status, n.version, n.member, n.difficulty,
           ARRAY[n.node_id] AS ids, jsonb_build_array() AS ancestors
    FROM live n WHERE n.parent_node_id IS NULL AND n.siblings=1
    UNION ALL
    SELECT c.node_id, c.status, c.version, c.member, c.difficulty, p.ids || c.node_id,
           p.ancestors || jsonb_build_object('node_id', p.node_id,
               'difficulty', p.difficulty, 'child_count', c.siblings)
    FROM tree p JOIN live c ON c.parent_node_id=p.node_id
), solved AS (
    SELECT ancestor, min(lower(t.member)) AS first_solver, max(lower(t.member)) AS last_solver
    FROM tree t CROSS JOIN LATERAL unnest(t.ids) AS a(ancestor)
    WHERE t.status='VERIFIED' AND t.member IS NOT NULL GROUP BY ancestor
), child_counts AS (
    SELECT parent_node_id, count(*) AS children FROM live GROUP BY parent_node_id
)
INSERT INTO points_claim_outbox(
    claim_type, task_id, node_id, node_version, member_id, difficulty, settled_at,
    extra_evidence, evidence_parent_node_id, evidence_parent_version, wire_key_version
)
SELECT 'DECOMP_ACCEPTED', $1, n.node_id, n.version, e.split_member_id, n.difficulty,
       extract(epoch FROM statement_timestamp()),
       jsonb_build_object(
           'merged', true, 'verified_leaf', true,
           'root_budget_difficulty', b.difficulty,
           'self_decomposed', s.first_solver=lower(e.split_member_id)
                              AND s.last_solver=lower(e.split_member_id),
           'reduction_bps', CASE WHEN c.children=1 THEN 0 ELSE 10000 END,
           'subtree_path', n.ancestors || jsonb_build_object('node_id', n.node_id,
               'difficulty', n.difficulty, 'child_count', c.children)
       ), n.node_id, n.version, 3
FROM tree n
JOIN budget b ON b.difficulty IS NOT NULL
JOIN points_decomposition_evidence e ON e.task_id=$1
    AND e.parent_node_id=n.node_id AND e.parent_version=n.version
JOIN solved s ON s.ancestor=n.node_id
JOIN child_counts c ON c.parent_node_id=n.node_id
WHERE n.status='DECOMPOSED' AND e.split_member_id IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM points_claim_outbox o
    WHERE o.claim_type='SPLIT_INVALIDATED' AND o.task_id=$1
      AND o.node_id=n.node_id AND o.node_version=n.version
  )
ORDER BY n.node_id
ON CONFLICT ON CONSTRAINT points_outbox_event_identity DO NOTHING
"#;

#[cfg(test)]
mod tests {
    use super::points_idempotency_key;

    #[test]
    fn framed_keys_keep_colon_bearing_tuples_distinct() {
        let left = points_idempotency_key("PROOF_SOLVED", "a:b", "c", 1, "", 2);
        let right = points_idempotency_key("PROOF_SOLVED", "a", "b:c", 1, "", 2);
        assert_ne!(left, right);
    }

    #[test]
    fn framed_leaf_keys_are_distinct_from_each_other_and_base_claim() {
        let base = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "", 2);
        let first = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "leaf:one", 2);
        let second = points_idempotency_key("DECOMP_ACCEPTED", "a:b", "c", 1, "leaf", 2);
        assert_ne!(base, first);
        assert_ne!(first, second);
    }
}
