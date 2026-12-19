//! #725 B-batch E1 (#826, #833): PostgreSQL persistence for the server-side
//! closeout delivery ledger.
//!
//! All first-time delivery checks (idempotent replay, authoritative
//! `explorations` row lock, node-scope subtree check, active lease vs. verified
//! post-handoff backfill, `exploration_events` attribution and producer-kind
//! check, atomic fingerprint deduplication, and delivery + audit-event insert)
//! execute inside a single PostgreSQL read-write transaction.

use super::*;
use async_trait::async_trait;
use pm_domain::research_closeout::{
    canonical_fingerprint_key, delivery_blocker_reason, direction_sha256, normalize_direction,
    normalize_event_ids, same_receipt_content, CloseoutDeliveryAuthorityCheck,
    CloseoutDeliveryBlockerQuery, CloseoutDeliveryEventRecord, CloseoutDeliveryPage,
    CloseoutDeliveryRecord, RecordCloseoutDeliveryOutcome, ALLOWED_PRODUCER_EVENT_KINDS,
    HANDOFF_BACKFILL_EVENT_KINDS,
};
use sqlx::Row;
use std::collections::BTreeSet;

pub(super) const DELIVERY_COLUMNS: &str = "delivery_id, project_id, task_id, target_version, \
    direction, direction_sha256, input_fingerprint, attempt_purpose, work_id, \
    member_id, instance_id, epoch, event_ids, status, review_version, \
    supersedes_delivery_id, created_at, updated_at";

const MAX_LIST_LIMIT: i64 = 200;

#[async_trait]
pub trait ResearchCloseoutRepository: Send + Sync {
    /// Atomically checks idempotent replay, verifies the authoritative work
    /// order / lease (or verified post-handoff backfill) and referenced events,
    /// enforces per-fingerprint deduplication under a transaction-scoped
    /// advisory lock, and inserts the delivery plus its `submitted` audit row.
    async fn record_closeout_delivery(
        &self,
        record: &CloseoutDeliveryRecord,
        submit_event: &CloseoutDeliveryEventRecord,
        check: &CloseoutDeliveryAuthorityCheck,
    ) -> Result<RecordCloseoutDeliveryOutcome, DataError>;

    async fn closeout_delivery_by_attempt(
        &self,
        work_id: u64,
        epoch: u64,
        member_id: &str,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError>;

    async fn closeout_delivery_by_id(
        &self,
        delivery_id: i64,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError>;

    async fn list_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_delivery_id: i64,
        limit: i64,
    ) -> Result<CloseoutDeliveryPage, DataError>;

    /// Active (`delivered_pending_review` / `accepted`) deliveries sharing the
    /// dedup fingerprint (indexed by `direction_sha256`), ordered by
    /// `delivery_id ASC`.
    async fn list_active_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: u64,
        direction_sha256: &str,
        input_fingerprint: &str,
    ) -> Result<Vec<CloseoutDeliveryRecord>, DataError>;

    /// Conditional status transition inside one transaction (`FOR UPDATE`).
    /// Increments `review_version`, appends the audit event, and returns the
    /// updated delivery alongside its full ordered event trail from the same
    /// snapshot. Returns `Ok(None)` when the delivery does not exist.
    #[allow(clippy::too_many_arguments)]
    async fn transition_closeout_delivery(
        &self,
        delivery_id: i64,
        expected_epoch: u64,
        expected_review_version: Option<u64>,
        expected_status: Option<&str>,
        allowed_from: &[&str],
        new_status: &str,
        event: &CloseoutDeliveryEventRecord,
    ) -> Result<Option<(CloseoutDeliveryRecord, Vec<CloseoutDeliveryEventRecord>)>, DataError>;

    async fn list_closeout_delivery_events(
        &self,
        delivery_id: i64,
    ) -> Result<Vec<CloseoutDeliveryEventRecord>, DataError>;
}

fn i64_of(value: u64, field: &str) -> Result<i64, DataError> {
    i64::try_from(value)
        .map_err(|_| DataError::Query(format!("{field} is out of the BIGINT range")))
}

fn u64_from_i64(value: i64, field: &str) -> Result<u64, DataError> {
    u64::try_from(value)
        .map_err(|_| DataError::Decode(format!("{field} is negative in database row: {value}")))
}

fn u64_from_i32(value: i32, field: &str) -> Result<u64, DataError> {
    u64::try_from(value)
        .map_err(|_| DataError::Decode(format!("{field} is negative in database row: {value}")))
}

pub(super) fn delivery_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<CloseoutDeliveryRecord, DataError> {
    let raw_events: serde_json::Value = row.try_get("event_ids")?;
    let items = raw_events.as_array().ok_or_else(|| {
        DataError::Decode("research_closeout_deliveries.event_ids is not a JSON array".into())
    })?;
    let mut event_ids = Vec::with_capacity(items.len());
    for item in items {
        let id = item.as_u64().ok_or_else(|| {
            DataError::Decode(format!(
                "research_closeout_deliveries.event_ids contains non-integer element: {item}"
            ))
        })?;
        event_ids.push(id);
    }
    Ok(CloseoutDeliveryRecord {
        delivery_id: row.try_get("delivery_id")?,
        project_id: row.try_get("project_id")?,
        task_id: row.try_get("task_id")?,
        target_version: u64_from_i64(row.try_get("target_version")?, "target_version")?,
        direction: row.try_get("direction")?,
        direction_sha256: row.try_get("direction_sha256")?,
        input_fingerprint: row.try_get("input_fingerprint")?,
        attempt_purpose: row.try_get("attempt_purpose")?,
        work_id: u64_from_i64(row.try_get("work_id")?, "work_id")?,
        member_id: row.try_get("member_id")?,
        instance_id: row.try_get("instance_id")?,
        epoch: u64_from_i64(row.try_get("epoch")?, "epoch")?,
        event_ids,
        status: row.try_get("status")?,
        review_version: u64_from_i64(row.try_get("review_version")?, "review_version")?,
        supersedes_delivery_id: row.try_get("supersedes_delivery_id")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn event_from_row(row: &sqlx::postgres::PgRow) -> Result<CloseoutDeliveryEventRecord, DataError> {
    Ok(CloseoutDeliveryEventRecord {
        event_id: row.try_get("event_id")?,
        delivery_id: row.try_get("delivery_id")?,
        actor_member: row.try_get("actor_member")?,
        actor_role: row.try_get("actor_role")?,
        action: row.try_get("action")?,
        note: row.try_get("note")?,
        created_at: row.try_get("created_at")?,
    })
}

fn receipt_matches(stored: &CloseoutDeliveryRecord, incoming: &CloseoutDeliveryRecord) -> bool {
    if same_receipt_content(stored, incoming) {
        return true;
    }
    let mut normalized_stored = stored.clone();
    normalized_stored.event_ids = normalize_event_ids(&stored.event_ids);
    same_receipt_content(&normalized_stored, incoming)
}

// Both first submission and restoring a disputed receipt must serialize
// on this key. Read competitors in a separate statement *after* the lock.
async fn lock_fingerprint(
    db: &mut sqlx::PgConnection,
    canonical: &CloseoutDeliveryRecord,
) -> Result<(), DataError> {
    let fp_key = canonical_fingerprint_key(
        &canonical.project_id,
        &canonical.task_id,
        canonical.target_version,
        &canonical.direction_sha256,
        &canonical.input_fingerprint,
    );
    sqlx::query(
        "SELECT pg_catalog.pg_advisory_xact_lock(\
                 pg_catalog.hashtext(pg_catalog.current_schema() || ':closeout_fp'), \
                 pg_catalog.hashtext($1)\
             )",
    )
    .bind(&fp_key)
    .execute(&mut *db)
    .await?;

    Ok(())
}

async fn fingerprint_blocker(
    db: &mut sqlx::PgConnection,
    canonical: &CloseoutDeliveryRecord,
    privileged: bool,
) -> Result<Option<String>, DataError> {
    let target_version_i64 = i64_of(canonical.target_version, "target_version")?;
    let active_rows = sqlx::query(&format!(
        "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE project_id = $1 AND task_id = $2 AND target_version = $3 \
               AND direction_sha256 = $4 AND input_fingerprint = $5 \
               AND status IN ('delivered_pending_review', 'accepted') \
             ORDER BY delivery_id ASC"
    ))
    .bind(&canonical.project_id)
    .bind(&canonical.task_id)
    .bind(target_version_i64)
    .bind(&canonical.direction_sha256)
    .bind(&canonical.input_fingerprint)
    .fetch_all(&mut *db)
    .await?;
    let active: Vec<CloseoutDeliveryRecord> = active_rows
        .iter()
        .map(delivery_from_row)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|item| item.direction == canonical.direction)
        .collect();
    let blocker_query = CloseoutDeliveryBlockerQuery {
        project_id: canonical.project_id.clone(),
        task_id: canonical.task_id.clone(),
        target_version: canonical.target_version,
        direction: Some(canonical.direction.clone()),
        direction_sha256: Some(canonical.direction_sha256.clone()),
        input_fingerprint: canonical.input_fingerprint.clone(),
        attempt_purpose: canonical.attempt_purpose.clone(),
        work_id: Some(canonical.work_id),
    };
    Ok(delivery_blocker_reason(
        &active,
        &blocker_query,
        Some(&canonical.member_id),
        privileged,
    ))
}

#[async_trait]
impl ResearchCloseoutRepository for PgRepositories {
    async fn record_closeout_delivery(
        &self,
        record: &CloseoutDeliveryRecord,
        submit_event: &CloseoutDeliveryEventRecord,
        check: &CloseoutDeliveryAuthorityCheck,
    ) -> Result<RecordCloseoutDeliveryOutcome, DataError> {
        let mut canonical = record.clone();
        canonical.direction = normalize_direction(&record.direction);
        canonical.direction_sha256 = direction_sha256(&canonical.direction);
        canonical.event_ids = normalize_event_ids(&record.event_ids);
        canonical.review_version = 0;

        let target_version_i64 = i64_of(canonical.target_version, "target_version")?;
        let work_id_i64 = i64_of(canonical.work_id, "work_id")?;
        let epoch_i64 = i64_of(canonical.epoch, "epoch")?;
        let mut event_ids_i64 = Vec::with_capacity(canonical.event_ids.len());
        for &event_id in &canonical.event_ids {
            event_ids_i64.push(i64_of(event_id, "event_id")?);
        }

        let mut tx = self.pool.begin_read_write().await?;

        lock_fingerprint(&mut tx, &canonical).await?;

        // 1) Idempotent replay of the same (work_id, epoch, member_id) attempt.
        if let Some(row) = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE work_id = $1 AND epoch = $2 AND member_id = $3"
        ))
        .bind(work_id_i64)
        .bind(epoch_i64)
        .bind(&canonical.member_id)
        .fetch_optional(&mut *tx)
        .await?
        {
            let stored = delivery_from_row(&row)?;
            let same = receipt_matches(&stored, &canonical);
            tx.commit().await?;
            return Ok(if same {
                RecordCloseoutDeliveryOutcome::Stored {
                    delivery: stored,
                    created: false,
                }
            } else {
                RecordCloseoutDeliveryOutcome::ReceiptContentConflict
            });
        }

        // 2) Authoritative work-order check under FOR SHARE.
        let order_row = sqlx::query(
            "SELECT w.task_id, w.node_id, w.version, w.direction, w.operator, w.agent,
                    w.epoch, w.status, w.expires_at, n.version AS node_version,
                    (n.status NOT IN ('VERIFIED', 'PRUNED') AND s.enabled = 1 AND
                     (t.status = 'ACTIVE' OR
                      (t.status = 'GOLDBACH_STANDBY' AND NOT (
                        EXISTS (SELECT FROM exploration_events e WHERE e.work_id = w.work_id AND e.kind = 'goldbach_issued')
                        OR (w.planner_agent = 'goldbach-gateway:auto' AND w.delegated_by <> 'goldbach-gateway')
                      )))) AS available
             FROM explorations w
             JOIN nodes n ON n.task_id = w.task_id AND n.node_id = w.node_id
             JOIN tasks t ON t.task_id = w.task_id
             JOIN exploration_settings s ON s.task_id = w.task_id
             WHERE w.work_id = $1 FOR SHARE OF w, n, t, s",
        )
        .bind(work_id_i64)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(order_row) = order_row else {
            return Ok(RecordCloseoutDeliveryOutcome::WorkOrderNotFound);
        };
        let order_task_id: String = order_row.try_get("task_id")?;
        let order_node_id: String = order_row.try_get("node_id")?;
        let order_version = u64_from_i32(order_row.try_get("version")?, "explorations.version")?;
        let order_direction: String = order_row.try_get("direction")?;
        let order_operator: Option<String> = order_row.try_get("operator")?;
        let order_agent: Option<String> = order_row.try_get("agent")?;
        let order_epoch = u64_from_i32(order_row.try_get("epoch")?, "explorations.epoch")?;
        let order_status: String = order_row.try_get("status")?;
        let order_expires_at: Option<f64> = order_row.try_get("expires_at")?;

        if order_task_id != canonical.task_id {
            return Ok(RecordCloseoutDeliveryOutcome::TaskMismatch);
        }
        let node_version = u64_from_i32(order_row.try_get("node_version")?, "nodes.version")?;
        if order_version != node_version {
            return Ok(RecordCloseoutDeliveryOutcome::StaleVersion {
                current_version: node_version,
            });
        }
        if !order_row.try_get::<bool, _>("available")? {
            return Ok(RecordCloseoutDeliveryOutcome::LeaseStatusInvalid {
                status: "SUPERSEDED".into(),
            });
        }
        if order_version != canonical.target_version {
            return Ok(RecordCloseoutDeliveryOutcome::StaleVersion {
                current_version: order_version,
            });
        }
        if normalize_direction(&order_direction) != canonical.direction {
            return Ok(RecordCloseoutDeliveryOutcome::DirectionMismatch);
        }
        if !check.node_scope.is_empty()
            && !check.node_scope.iter().any(|scope| scope == &order_node_id)
        {
            let in_scope: bool = sqlx::query_scalar(
                "WITH RECURSIVE anc(node_id) AS ( \
                     SELECT $1::text \
                     UNION \
                     SELECT n.parent_node_id FROM nodes n \
                     JOIN anc a ON n.node_id = a.node_id \
                     WHERE n.task_id = $2 AND n.parent_node_id IS NOT NULL \
                 ) \
                 SELECT EXISTS (SELECT 1 FROM anc WHERE node_id = ANY($3))",
            )
            .bind(&order_node_id)
            .bind(&order_task_id)
            .bind(&check.node_scope)
            .fetch_one(&mut *tx)
            .await?;
            if !in_scope {
                return Ok(RecordCloseoutDeliveryOutcome::NodeOutOfScope);
            }
        }

        // 3) Lease authorization: either an active unexpired LEASED attempt or
        //    a verified post-handoff backfill backed by a non-revoked server
        //    `handoff`/`complete` event for the exact (work_id, epoch, operator, agent).
        if canonical.epoch > order_epoch {
            return Ok(RecordCloseoutDeliveryOutcome::StaleEpoch {
                current_epoch: order_epoch,
            });
        }
        let epoch_i32 = i32::try_from(canonical.epoch)
            .map_err(|_| DataError::Query("epoch exceeds exploration epoch range".into()))?;
        let active_lease = order_status == "LEASED"
            && order_epoch == canonical.epoch
            && order_operator.as_deref() == Some(canonical.member_id.as_str())
            && order_agent.as_deref() == Some(canonical.instance_id.as_str())
            && order_expires_at.is_some_and(|exp| exp.is_finite() && exp > check.now);

        if !active_lease {
            let revoked: bool = sqlx::query_scalar(
                "SELECT EXISTS (\
                     SELECT 1 FROM exploration_events \
                     WHERE work_id = $1 AND epoch = $2 AND kind = 'revoked'\
                 )",
            )
            .bind(work_id_i64)
            .bind(epoch_i32)
            .fetch_one(&mut *tx)
            .await?;
            if revoked {
                return Ok(RecordCloseoutDeliveryOutcome::AttemptRevoked);
            }
            let is_recovery = matches!(
                canonical.attempt_purpose.as_str(),
                "handover_recovery" | "recovered_handoff"
            );
            let has_backfill_event = if is_recovery && !event_ids_i64.is_empty() {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (\
                     SELECT 1 FROM exploration_events \
                     WHERE work_id = $1 AND epoch = $2 \
                       AND operator = $3 AND agent = $4 \
                       AND kind = ANY($5) AND event_id = ANY($6)\
                 )",
                )
                .bind(work_id_i64)
                .bind(epoch_i32)
                .bind(&canonical.member_id)
                .bind(&canonical.instance_id)
                .bind(&HANDOFF_BACKFILL_EVENT_KINDS[..])
                .bind(&event_ids_i64)
                .fetch_one(&mut *tx)
                .await?
            } else {
                false
            };
            if !has_backfill_event {
                if order_epoch != canonical.epoch {
                    return Ok(RecordCloseoutDeliveryOutcome::StaleEpoch {
                        current_epoch: order_epoch,
                    });
                }
                if order_status == "LEASED" {
                    if order_operator.as_deref() != Some(canonical.member_id.as_str()) {
                        return Ok(RecordCloseoutDeliveryOutcome::LeaseNotHeld);
                    }
                    if order_agent.as_deref() != Some(canonical.instance_id.as_str()) {
                        return Ok(RecordCloseoutDeliveryOutcome::InstanceMismatch);
                    }
                    return Ok(RecordCloseoutDeliveryOutcome::LeaseExpired);
                }
                return Ok(RecordCloseoutDeliveryOutcome::LeaseStatusInvalid {
                    status: order_status,
                });
            }
        }

        // 4) Event attribution & allowed producer kind check.
        if !event_ids_i64.is_empty() {
            let matched: Vec<i64> = sqlx::query_scalar(
                "SELECT event_id FROM exploration_events \
                 WHERE work_id = $1 AND event_id = ANY($2) \
                   AND epoch = $3 AND operator = $4 AND agent = $5 \
                   AND kind = ANY($6)",
            )
            .bind(work_id_i64)
            .bind(&event_ids_i64)
            .bind(epoch_i32)
            .bind(&canonical.member_id)
            .bind(&canonical.instance_id)
            .bind(&ALLOWED_PRODUCER_EVENT_KINDS[..])
            .fetch_all(&mut *tx)
            .await?;
            let found: BTreeSet<u64> = matched
                .into_iter()
                .map(|id| u64_from_i64(id, "exploration_events.event_id"))
                .collect::<Result<_, _>>()?;
            let missing: Vec<u64> = canonical
                .event_ids
                .iter()
                .copied()
                .filter(|id| !found.contains(id))
                .collect();
            if !missing.is_empty() {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidEvents {
                    missing_or_mismatched: missing,
                });
            }
        }

        // 5) Atomic fingerprint deduplication check (indexed by direction_sha256).
        if let Some(reason) =
            fingerprint_blocker(&mut tx, &canonical, check.viewer_privileged).await?
        {
            return Ok(RecordCloseoutDeliveryOutcome::DuplicateBlocked { reason });
        }

        // 5a) Validate optional `supersedes_delivery_id` inside the same tx:
        //     must reference the caller's own earlier `repair` or `retracted`
        //     delivery for the exact same (project_id, task_id, direction).
        if let Some(sup_id) = canonical.supersedes_delivery_id {
            if sup_id <= 0 {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "supersedes_delivery_id must be positive".into(),
                });
            }
            let sup_row = sqlx::query(
                "SELECT project_id, task_id, direction, direction_sha256, member_id, status \
                 FROM research_closeout_deliveries WHERE delivery_id = $1 FOR SHARE",
            )
            .bind(sup_id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some(sup_row) = sup_row else {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "referenced prior delivery does not exist".into(),
                });
            };
            let sup_member: String = sup_row.try_get("member_id")?;
            let sup_project: String = sup_row.try_get("project_id")?;
            let sup_task: String = sup_row.try_get("task_id")?;
            let sup_dir_sha: String = sup_row.try_get("direction_sha256")?;
            let sup_dir: String = sup_row.try_get("direction")?;
            let sup_status: String = sup_row.try_get("status")?;
            if sup_member != canonical.member_id
                || sup_project != canonical.project_id
                || sup_task != canonical.task_id
                || sup_dir_sha != canonical.direction_sha256
                || sup_dir != canonical.direction
            {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: "supersedes_delivery_id must match your own delivery for the same project, task and direction".into(),
                });
            }
            if !matches!(sup_status.as_str(), "repair" | "retracted") {
                return Ok(RecordCloseoutDeliveryOutcome::InvalidSupersedes {
                    reason: format!(
                        "supersedes_delivery_id status {sup_status} is not repair or retracted"
                    ),
                });
            }
        }

        // 6) Insert delivery + append-only `submitted` audit event.
        let inserted: Option<i64> = sqlx::query_scalar(
            "INSERT INTO research_closeout_deliveries \
             (project_id, task_id, target_version, direction, direction_sha256, \
              input_fingerprint, attempt_purpose, work_id, member_id, instance_id, \
              epoch, event_ids, status, review_version, supersedes_delivery_id, \
              created_at, updated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,0,$14,$15,$16) \
             ON CONFLICT (work_id, epoch, member_id) DO NOTHING \
             RETURNING delivery_id",
        )
        .bind(&canonical.project_id)
        .bind(&canonical.task_id)
        .bind(target_version_i64)
        .bind(&canonical.direction)
        .bind(&canonical.direction_sha256)
        .bind(&canonical.input_fingerprint)
        .bind(&canonical.attempt_purpose)
        .bind(work_id_i64)
        .bind(&canonical.member_id)
        .bind(&canonical.instance_id)
        .bind(epoch_i64)
        .bind(serde_json::json!(&canonical.event_ids))
        .bind(&canonical.status)
        .bind(canonical.supersedes_delivery_id)
        .bind(canonical.created_at)
        .bind(canonical.updated_at)
        .fetch_optional(&mut *tx)
        .await?;

        if let Some(delivery_id) = inserted {
            sqlx::query(
                "INSERT INTO research_closeout_delivery_events \
                 (delivery_id, actor_member, actor_role, action, note, created_at) \
                 VALUES ($1,$2,$3,$4,$5,$6)",
            )
            .bind(delivery_id)
            .bind(&submit_event.actor_member)
            .bind(&submit_event.actor_role)
            .bind(&submit_event.action)
            .bind(&submit_event.note)
            .bind(submit_event.created_at)
            .execute(&mut *tx)
            .await?;
            let row = sqlx::query(&format!(
                "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
                 WHERE delivery_id = $1"
            ))
            .bind(delivery_id)
            .fetch_one(&mut *tx)
            .await?;
            let stored = delivery_from_row(&row)?;
            tx.commit().await?;
            return Ok(RecordCloseoutDeliveryOutcome::Stored {
                delivery: stored,
                created: true,
            });
        }

        // Defensive path when a concurrent attempt collided on (work_id, epoch,
        // member_id) under a different fingerprint key.
        let existing_row = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE work_id = $1 AND epoch = $2 AND member_id = $3"
        ))
        .bind(work_id_i64)
        .bind(epoch_i64)
        .bind(&canonical.member_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(existing_row) = existing_row else {
            return Err(DataError::Conflict(
                "concurrent delivery receipt conflict; please retry".into(),
            ));
        };
        let stored = delivery_from_row(&existing_row)?;
        let same = receipt_matches(&stored, &canonical);
        tx.commit().await?;
        Ok(if same {
            RecordCloseoutDeliveryOutcome::Stored {
                delivery: stored,
                created: false,
            }
        } else {
            RecordCloseoutDeliveryOutcome::ReceiptContentConflict
        })
    }

    async fn closeout_delivery_by_attempt(
        &self,
        work_id: u64,
        epoch: u64,
        member_id: &str,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        let row = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE work_id = $1 AND epoch = $2 AND member_id = $3"
        ))
        .bind(i64_of(work_id, "work_id")?)
        .bind(i64_of(epoch, "epoch")?)
        .bind(member_id)
        .fetch_optional(self.pool.pool())
        .await?;
        row.as_ref().map(delivery_from_row).transpose()
    }

    async fn closeout_delivery_by_id(
        &self,
        delivery_id: i64,
    ) -> Result<Option<CloseoutDeliveryRecord>, DataError> {
        let row = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE delivery_id = $1"
        ))
        .bind(delivery_id)
        .fetch_optional(self.pool.pool())
        .await?;
        row.as_ref().map(delivery_from_row).transpose()
    }

    async fn list_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_delivery_id: i64,
        limit: i64,
    ) -> Result<CloseoutDeliveryPage, DataError> {
        let page_size = limit.clamp(1, MAX_LIST_LIMIT);
        let rows = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE project_id = $1 AND task_id = $2 \
               AND delivery_id > $3 \
               AND ($4::text IS NULL OR member_id = $4) \
             ORDER BY delivery_id ASC LIMIT $5"
        ))
        .bind(project_id)
        .bind(task_id)
        .bind(after_delivery_id.max(0))
        .bind(member_filter)
        .bind(page_size + 1)
        .fetch_all(self.pool.pool())
        .await?;
        let mut deliveries: Vec<CloseoutDeliveryRecord> = rows
            .iter()
            .map(delivery_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let has_more = deliveries.len() > page_size as usize;
        if has_more {
            deliveries.truncate(page_size as usize);
        }
        let next_after_delivery_id = if has_more {
            deliveries.last().map(|item| item.delivery_id)
        } else {
            None
        };
        Ok(CloseoutDeliveryPage {
            deliveries,
            has_more,
            next_after_delivery_id,
        })
    }

    async fn list_active_closeout_deliveries(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: u64,
        direction_sha: &str,
        input_fingerprint: &str,
    ) -> Result<Vec<CloseoutDeliveryRecord>, DataError> {
        let rows = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE project_id = $1 AND task_id = $2 AND target_version = $3 \
               AND direction_sha256 = $4 AND input_fingerprint = $5 \
               AND status IN ('delivered_pending_review', 'accepted') \
             ORDER BY delivery_id ASC"
        ))
        .bind(project_id)
        .bind(task_id)
        .bind(i64_of(target_version, "target_version")?)
        .bind(direction_sha)
        .bind(input_fingerprint)
        .fetch_all(self.pool.pool())
        .await?;
        rows.iter().map(delivery_from_row).collect()
    }

    async fn transition_closeout_delivery(
        &self,
        delivery_id: i64,
        expected_epoch: u64,
        expected_review_version: Option<u64>,
        expected_status: Option<&str>,
        allowed_from: &[&str],
        new_status: &str,
        event: &CloseoutDeliveryEventRecord,
    ) -> Result<Option<(CloseoutDeliveryRecord, Vec<CloseoutDeliveryEventRecord>)>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let row = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE delivery_id = $1 FOR UPDATE"
        ))
        .bind(delivery_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let current = delivery_from_row(&row)?;
        if current.epoch != expected_epoch {
            return Err(DataError::Conflict(
                "stale delivery epoch: the reviewer observed an old generation".into(),
            ));
        }
        if let Some(expected_rv) = expected_review_version {
            if current.review_version != expected_rv {
                return Err(DataError::Conflict(format!(
                    "stale review_version: expected {expected_rv}, current is {}",
                    current.review_version
                )));
            }
        }
        if let Some(expected_st) = expected_status {
            if current.status != expected_st {
                return Err(DataError::Conflict(format!(
                    "stale delivery status: expected {expected_st}, current is {}",
                    current.status
                )));
            }
        }
        if !allowed_from.contains(&current.status.as_str()) {
            return Err(DataError::Conflict(format!(
                "delivery status {} does not allow this decision",
                current.status
            )));
        }
        // A pending receipt already owns its slot. A disputed one released
        // it, so a concurrent submission may have acquired it in the meantime.
        if current.status == "disputed" && new_status == "accepted" {
            lock_fingerprint(&mut tx, &current).await?;
            if let Some(reason) = fingerprint_blocker(&mut tx, &current, false).await? {
                return Err(DataError::Conflict(reason));
            }
        }
        sqlx::query(
            "UPDATE research_closeout_deliveries \
             SET status = $2, review_version = review_version + 1, updated_at = $3 \
             WHERE delivery_id = $1",
        )
        .bind(delivery_id)
        .bind(new_status)
        .bind(event.created_at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO research_closeout_delivery_events \
             (delivery_id, actor_member, actor_role, action, note, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(delivery_id)
        .bind(&event.actor_member)
        .bind(&event.actor_role)
        .bind(&event.action)
        .bind(&event.note)
        .bind(event.created_at)
        .execute(&mut *tx)
        .await?;
        if matches!(new_status, "accepted" | "retracted") {
            sqlx::query(
                "UPDATE research_closeout_review_assignments \
                 SET status = CASE \
                         WHEN $3 <> 'retracted' AND reviewer_member = $2 THEN 'completed' \
                         ELSE 'released' \
                     END, \
                     updated_at = $4 \
                 WHERE delivery_id = $1 AND status = 'assigned'",
            )
            .bind(delivery_id)
            .bind(&event.actor_member)
            .bind(&event.action)
            .bind(event.created_at)
            .execute(&mut *tx)
            .await?;
        } else if event.action != "retracted" {
            sqlx::query(
                "UPDATE research_closeout_review_assignments \
                 SET status = 'completed', updated_at = $3 \
                 WHERE delivery_id = $1 AND reviewer_member = $2 AND status = 'assigned'",
            )
            .bind(delivery_id)
            .bind(&event.actor_member)
            .bind(event.created_at)
            .execute(&mut *tx)
            .await?;
        }
        let updated_row = sqlx::query(&format!(
            "SELECT {DELIVERY_COLUMNS} FROM research_closeout_deliveries \
             WHERE delivery_id = $1"
        ))
        .bind(delivery_id)
        .fetch_one(&mut *tx)
        .await?;
        let updated = delivery_from_row(&updated_row)?;
        let event_rows = sqlx::query(
            "SELECT event_id, delivery_id, actor_member, actor_role, action, note, \
                    created_at \
             FROM research_closeout_delivery_events WHERE delivery_id = $1 \
             ORDER BY event_id ASC",
        )
        .bind(delivery_id)
        .fetch_all(&mut *tx)
        .await?;
        let events = event_rows
            .iter()
            .map(event_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        tx.commit().await?;
        Ok(Some((updated, events)))
    }

    async fn list_closeout_delivery_events(
        &self,
        delivery_id: i64,
    ) -> Result<Vec<CloseoutDeliveryEventRecord>, DataError> {
        let rows = sqlx::query(
            "SELECT event_id, delivery_id, actor_member, actor_role, action, note, \
                    created_at \
             FROM research_closeout_delivery_events WHERE delivery_id = $1 \
             ORDER BY event_id ASC",
        )
        .bind(delivery_id)
        .fetch_all(self.pool.pool())
        .await?;
        rows.iter().map(event_from_row).collect()
    }
}
