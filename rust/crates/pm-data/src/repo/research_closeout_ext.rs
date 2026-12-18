//! #725 B-batch E1 (#826, #833 §2.7): PostgreSQL persistence for the extended
//! closeout ledger (review assignments, append-only contribution receipts,
//! persistent aux tasks with atomic CAS `claim`, project subscriptions,
//! persistent inbox, E3 `ReactivationSuggestion`, and cross-task summary).

use super::research_closeout::{delivery_from_row, DELIVERY_COLUMNS};
use super::*;
use async_trait::async_trait;
use pm_domain::research_closeout_ext::{
    AuxTaskRecord, CancelAuxTaskOutcome, CloseoutTaskSummary, ContributionReceiptPage,
    ContributionReceiptRecord, InboxEventInput, InboxItemRecord, InboxPage,
    ProjectSubscriptionRecord, ReviewAssignmentRecord, ReviewQueueEntry, UpsertReactivationOutcome,
};
use pm_domain::research_reuse::{AffectedResearchRoute, ReactivationSuggestion, ToolkitChangeKind};
use serde_json::Value;
use sqlx::Row;
use std::collections::BTreeMap;

const MAX_PAGE_LIMIT: i64 = 200;

const RECEIPT_COLUMNS: &str = "receipt_id, project_id, task_id, delivery_id, member_id, kind, \
    units, note, reversal_of, idempotency_key, issued_by, created_at";

const AUX_COLUMNS: &str = "aux_id, project_id, task_id, kind, input_snapshot, state, created_by, \
    lease_member, lease_instance, lease_epoch, lease_expires_at, result, handoff_note, \
    reviewer_member, created_at, updated_at";

const INBOX_COLUMNS: &str = "inbox_id, project_id, task_id, recipient_member, recipient_instance, \
    event_id, work_id, kind, payload, status, due_at, created_at, updated_at";

#[async_trait]
pub trait ResearchCloseoutExtendedRepository: Send + Sync {
    async fn assign_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        assigned_by: &str,
        now: f64,
    ) -> Result<(ReviewAssignmentRecord, bool), DataError>;

    async fn release_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError>;

    async fn complete_reviewer_assignment(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError>;

    async fn is_assigned_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
    ) -> Result<bool, DataError>;

    async fn list_review_queue(
        &self,
        reviewer_member: &str,
        limit: i64,
    ) -> Result<Vec<ReviewQueueEntry>, DataError>;

    async fn issue_contribution_receipt(
        &self,
        record: &ContributionReceiptRecord,
    ) -> Result<(ContributionReceiptRecord, bool), DataError>;

    async fn reverse_contribution_receipt(
        &self,
        original_receipt_id: &str,
        reversal_receipt_id: &str,
        idempotency_key: &str,
        note: &str,
        issued_by: &str,
        now: f64,
    ) -> Result<(ContributionReceiptRecord, bool), DataError>;

    async fn list_contribution_receipts(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_receipt_id: Option<&str>,
        limit: i64,
    ) -> Result<ContributionReceiptPage, DataError>;

    async fn create_aux_task(&self, record: &AuxTaskRecord) -> Result<AuxTaskRecord, DataError>;

    async fn get_aux_task(&self, aux_id: &str) -> Result<Option<AuxTaskRecord>, DataError>;

    async fn list_aux_tasks(
        &self,
        project_id: &str,
        task_id: &str,
        state_filter: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuxTaskRecord>, DataError>;

    async fn claim_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError>;

    async fn renew_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError>;

    #[allow(clippy::too_many_arguments)]
    async fn handoff_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError>;

    #[allow(clippy::too_many_arguments)]
    async fn submit_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        result: &Value,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError>;

    async fn cancel_aux_task(
        &self,
        aux_id: &str,
        actor_member: &str,
        privileged: bool,
        note: &str,
        now: f64,
    ) -> Result<CancelAuxTaskOutcome, DataError>;

    async fn accept_aux_task(
        &self,
        aux_id: &str,
        reviewer_member: &str,
        note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError>;

    async fn subscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(ProjectSubscriptionRecord, bool), DataError>;

    async fn unsubscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
    ) -> Result<bool, DataError>;

    async fn list_subscriptions(
        &self,
        member_id: &str,
    ) -> Result<Vec<ProjectSubscriptionRecord>, DataError>;

    #[allow(clippy::too_many_arguments)]
    async fn ingest_inbox_items(
        &self,
        project_id: &str,
        task_id: &str,
        recipient_member: &str,
        recipient_instance: &str,
        events: &[InboxEventInput],
        now: f64,
    ) -> Result<usize, DataError>;

    async fn list_inbox_items(
        &self,
        recipient_member: &str,
        recipient_instance: &str,
        after_inbox_id: i64,
        limit: i64,
    ) -> Result<InboxPage, DataError>;

    async fn ack_inbox_item(
        &self,
        inbox_id: i64,
        recipient_member: &str,
        recipient_instance: &str,
        action: &str,
        now: f64,
    ) -> Result<bool, DataError>;

    async fn escalate_inbox_items(
        &self,
        member_filter: Option<&str>,
        project_filter: Option<&str>,
        now: f64,
    ) -> Result<u64, DataError>;

    async fn upsert_reactivation_suggestion(
        &self,
        suggestion: &ReactivationSuggestion,
        now: f64,
    ) -> Result<UpsertReactivationOutcome, DataError>;

    async fn list_reactivation_suggestions(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ReactivationSuggestion>, DataError>;

    async fn summarize_closeout_tasks(
        &self,
        scopes: &[(String, String)],
        member_filter: Option<&str>,
        reviewer_filter: Option<&str>,
    ) -> Result<Vec<CloseoutTaskSummary>, DataError>;
}

fn pg_code(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.into_owned())
}

fn u64_i64(val: i64, field: &str) -> Result<u64, DataError> {
    u64::try_from(val).map_err(|_| DataError::Decode(format!("{field} is negative: {val}")))
}

fn i64_u64(val: u64, field: &str) -> Result<i64, DataError> {
    i64::try_from(val).map_err(|_| DataError::Query(format!("{field} overflows BIGINT")))
}

fn assignment_from_row(row: &sqlx::postgres::PgRow) -> Result<ReviewAssignmentRecord, DataError> {
    Ok(ReviewAssignmentRecord {
        assignment_id: row.try_get("assignment_id")?,
        delivery_id: row.try_get("delivery_id")?,
        reviewer_member: row.try_get("reviewer_member")?,
        assigned_by: row.try_get("assigned_by")?,
        status: row.try_get("status")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn receipt_from_row(row: &sqlx::postgres::PgRow) -> Result<ContributionReceiptRecord, DataError> {
    Ok(ContributionReceiptRecord {
        receipt_id: row.try_get("receipt_id")?,
        project_id: row.try_get("project_id")?,
        task_id: row.try_get("task_id")?,
        delivery_id: row.try_get("delivery_id")?,
        member_id: row.try_get("member_id")?,
        kind: row.try_get("kind")?,
        units: row.try_get("units")?,
        note: row.try_get("note")?,
        reversal_of: row.try_get("reversal_of")?,
        idempotency_key: row.try_get("idempotency_key")?,
        issued_by: row.try_get("issued_by")?,
        created_at: row.try_get("created_at")?,
    })
}

fn aux_from_row(row: &sqlx::postgres::PgRow) -> Result<AuxTaskRecord, DataError> {
    Ok(AuxTaskRecord {
        aux_id: row.try_get("aux_id")?,
        project_id: row.try_get("project_id")?,
        task_id: row.try_get("task_id")?,
        kind: row.try_get("kind")?,
        input_snapshot: row.try_get("input_snapshot")?,
        state: row.try_get("state")?,
        created_by: row.try_get("created_by")?,
        lease_member: row.try_get("lease_member")?,
        lease_instance: row.try_get("lease_instance")?,
        lease_epoch: u64_i64(row.try_get("lease_epoch")?, "lease_epoch")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        result: row.try_get("result")?,
        handoff_note: row.try_get("handoff_note")?,
        reviewer_member: row.try_get("reviewer_member")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn inbox_from_row(row: &sqlx::postgres::PgRow) -> Result<InboxItemRecord, DataError> {
    let work_id_raw: Option<i64> = row.try_get("work_id")?;
    let work_id = work_id_raw.map(|v| u64_i64(v, "work_id")).transpose()?;
    Ok(InboxItemRecord {
        inbox_id: row.try_get("inbox_id")?,
        project_id: row.try_get("project_id")?,
        task_id: row.try_get("task_id")?,
        recipient_member: row.try_get("recipient_member")?,
        recipient_instance: row.try_get("recipient_instance")?,
        event_id: u64_i64(row.try_get("event_id")?, "event_id")?,
        work_id,
        kind: row.try_get("kind")?,
        payload: row.try_get("payload")?,
        status: row.try_get("status")?,
        due_at: row.try_get("due_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn same_receipt_payload(a: &ContributionReceiptRecord, b: &ContributionReceiptRecord) -> bool {
    a.project_id == b.project_id
        && a.task_id == b.task_id
        && a.delivery_id == b.delivery_id
        && a.member_id == b.member_id
        && a.kind == b.kind
        && a.units == b.units
        && a.reversal_of == b.reversal_of
}

fn change_kind_str(kind: ToolkitChangeKind) -> &'static str {
    match kind {
        ToolkitChangeKind::Updated => "updated",
        ToolkitChangeKind::Retracted => "retracted",
    }
}

#[allow(clippy::too_many_arguments)]
async fn append_aux_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    aux_id: &str,
    actor_member: &str,
    actor_instance: &str,
    action: &str,
    lease_epoch: i64,
    note: &str,
    now: f64,
) -> Result<(), DataError> {
    sqlx::query(
        "INSERT INTO research_aux_events \
         (aux_id, actor_member, actor_instance, action, lease_epoch, note, created_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(aux_id)
    .bind(actor_member)
    .bind(actor_instance)
    .bind(action)
    .bind(lease_epoch)
    .bind(note)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[async_trait]
impl ResearchCloseoutExtendedRepository for PgRepositories {
    async fn assign_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        assigned_by: &str,
        now: f64,
    ) -> Result<(ReviewAssignmentRecord, bool), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let inserted = sqlx::query(
            "INSERT INTO research_closeout_review_assignments \
             (delivery_id, reviewer_member, assigned_by, status, created_at, updated_at) \
             VALUES ($1,$2,$3,'assigned',$4,$4) \
             ON CONFLICT (delivery_id, reviewer_member) WHERE status = 'assigned' DO NOTHING \
             RETURNING assignment_id, delivery_id, reviewer_member, assigned_by, status, created_at, updated_at",
        )
        .bind(delivery_id)
        .bind(reviewer_member)
        .bind(assigned_by)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await;
        match inserted {
            Ok(Some(row)) => {
                let rec = assignment_from_row(&row)?;
                tx.commit().await?;
                Ok((rec, true))
            }
            Ok(None) => {
                let existing = sqlx::query(
                    "SELECT assignment_id, delivery_id, reviewer_member, assigned_by, status, created_at, updated_at \
                     FROM research_closeout_review_assignments \
                     WHERE delivery_id = $1 AND reviewer_member = $2 AND status = 'assigned'",
                )
                .bind(delivery_id)
                .bind(reviewer_member)
                .fetch_one(&mut *tx)
                .await?;
                let rec = assignment_from_row(&existing)?;
                tx.commit().await?;
                Ok((rec, false))
            }
            Err(err) if pg_code(&err).as_deref() == Some("23503") => {
                Err(DataError::NotFound("delivery not found".into()))
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn release_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let res = sqlx::query(
            "UPDATE research_closeout_review_assignments \
             SET status = 'released', updated_at = $3 \
             WHERE delivery_id = $1 AND reviewer_member = $2 AND status = 'assigned'",
        )
        .bind(delivery_id)
        .bind(reviewer_member)
        .bind(now)
        .execute(self.pool.pool())
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn complete_reviewer_assignment(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let res = sqlx::query(
            "UPDATE research_closeout_review_assignments \
             SET status = 'completed', updated_at = $3 \
             WHERE delivery_id = $1 AND reviewer_member = $2 AND status = 'assigned'",
        )
        .bind(delivery_id)
        .bind(reviewer_member)
        .bind(now)
        .execute(self.pool.pool())
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn is_assigned_reviewer(
        &self,
        delivery_id: i64,
        reviewer_member: &str,
    ) -> Result<bool, DataError> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS ( \
                 SELECT 1 FROM research_closeout_review_assignments \
                 WHERE delivery_id = $1 AND reviewer_member = $2 AND status = 'assigned' \
             )",
        )
        .bind(delivery_id)
        .bind(reviewer_member)
        .fetch_one(self.pool.pool())
        .await?;
        Ok(exists)
    }

    async fn list_review_queue(
        &self,
        reviewer_member: &str,
        limit: i64,
    ) -> Result<Vec<ReviewQueueEntry>, DataError> {
        let page = limit.clamp(1, MAX_PAGE_LIMIT);
        let d_cols = DELIVERY_COLUMNS
            .split(',')
            .map(|c| format!("d.{}", c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT a.assignment_id, a.reviewer_member, a.assigned_by, \
                    a.status AS a_status, a.created_at AS a_created_at, a.updated_at AS a_updated_at, \
                    {d_cols} \
             FROM research_closeout_review_assignments a \
             JOIN research_closeout_deliveries d ON d.delivery_id = a.delivery_id \
             WHERE a.reviewer_member = $1 AND a.status = 'assigned' \
               AND d.status NOT IN ('accepted', 'retracted') \
             ORDER BY a.delivery_id ASC LIMIT $2"
        );
        let rows = sqlx::query(&sql)
            .bind(reviewer_member)
            .bind(page)
            .fetch_all(self.pool.pool())
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let delivery = delivery_from_row(row)?;
            let assignment = ReviewAssignmentRecord {
                assignment_id: row.try_get("assignment_id")?,
                delivery_id: delivery.delivery_id,
                reviewer_member: row.try_get("reviewer_member")?,
                assigned_by: row.try_get("assigned_by")?,
                status: row.try_get("a_status")?,
                created_at: row.try_get("a_created_at")?,
                updated_at: row.try_get("a_updated_at")?,
            };
            out.push(ReviewQueueEntry {
                assignment,
                delivery,
            });
        }
        Ok(out)
    }

    async fn issue_contribution_receipt(
        &self,
        record: &ContributionReceiptRecord,
    ) -> Result<(ContributionReceiptRecord, bool), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let inserted = sqlx::query(&format!(
            "INSERT INTO research_contribution_receipts \
             ({RECEIPT_COLUMNS}) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) \
             ON CONFLICT (idempotency_key) DO NOTHING \
             RETURNING {RECEIPT_COLUMNS}"
        ))
        .bind(&record.receipt_id)
        .bind(&record.project_id)
        .bind(&record.task_id)
        .bind(record.delivery_id)
        .bind(&record.member_id)
        .bind(&record.kind)
        .bind(record.units)
        .bind(&record.note)
        .bind(&record.reversal_of)
        .bind(&record.idempotency_key)
        .bind(&record.issued_by)
        .bind(record.created_at)
        .fetch_optional(&mut *tx)
        .await;
        match inserted {
            Ok(Some(row)) => {
                let stored = receipt_from_row(&row)?;
                tx.commit().await?;
                Ok((stored, true))
            }
            Ok(None) => {
                let row = sqlx::query(&format!(
                    "SELECT {RECEIPT_COLUMNS} FROM research_contribution_receipts \
                     WHERE idempotency_key = $1"
                ))
                .bind(&record.idempotency_key)
                .fetch_one(&mut *tx)
                .await?;
                let existing = receipt_from_row(&row)?;
                tx.commit().await?;
                if !same_receipt_payload(&existing, record) {
                    return Err(DataError::Conflict(
                        "idempotency_key already used for a different contribution receipt".into(),
                    ));
                }
                Ok((existing, false))
            }
            Err(err) if pg_code(&err).as_deref() == Some("23503") => Err(DataError::NotFound(
                "referenced delivery or receipt not found".into(),
            )),
            Err(err) if matches!(pg_code(&err).as_deref(), Some("23505" | "P0001")) => {
                Err(DataError::Conflict(err.to_string()))
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn reverse_contribution_receipt(
        &self,
        original_receipt_id: &str,
        reversal_receipt_id: &str,
        idempotency_key: &str,
        note: &str,
        issued_by: &str,
        now: f64,
    ) -> Result<(ContributionReceiptRecord, bool), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        if let Some(existing_row) = sqlx::query(&format!(
            "SELECT {RECEIPT_COLUMNS} FROM research_contribution_receipts \
             WHERE idempotency_key = $1"
        ))
        .bind(idempotency_key)
        .fetch_optional(&mut *tx)
        .await?
        {
            let existing = receipt_from_row(&existing_row)?;
            tx.commit().await?;
            if existing.kind != "reversal"
                || existing.reversal_of.as_deref() != Some(original_receipt_id)
            {
                return Err(DataError::Conflict(
                    "idempotency_key already used for a different receipt".into(),
                ));
            }
            return Ok((existing, false));
        }
        let orig_row = sqlx::query(&format!(
            "SELECT {RECEIPT_COLUMNS} FROM research_contribution_receipts \
             WHERE receipt_id = $1 FOR SHARE"
        ))
        .bind(original_receipt_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| DataError::NotFound("contribution receipt not found".into()))?;
        let orig = receipt_from_row(&orig_row)?;
        if orig.kind == "reversal" {
            return Err(DataError::Conflict(
                "cannot reverse a reversal receipt".into(),
            ));
        }
        let neg_units = orig
            .units
            .checked_neg()
            .ok_or_else(|| DataError::Conflict("units overflow on reversal".into()))?;
        let inserted = sqlx::query(&format!(
            "INSERT INTO research_contribution_receipts \
             ({RECEIPT_COLUMNS}) VALUES ($1,$2,$3,$4,$5,'reversal',$6,$7,$8,$9,$10,$11) \
             RETURNING {RECEIPT_COLUMNS}"
        ))
        .bind(reversal_receipt_id)
        .bind(&orig.project_id)
        .bind(&orig.task_id)
        .bind(orig.delivery_id)
        .bind(&orig.member_id)
        .bind(neg_units)
        .bind(note)
        .bind(original_receipt_id)
        .bind(idempotency_key)
        .bind(issued_by)
        .bind(now)
        .fetch_one(&mut *tx)
        .await;
        match inserted {
            Ok(row) => {
                let stored = receipt_from_row(&row)?;
                tx.commit().await?;
                Ok((stored, true))
            }
            Err(err) if pg_code(&err).as_deref() == Some("23505") => Err(DataError::Conflict(
                "contribution receipt already reversed".into(),
            )),
            Err(err) if pg_code(&err).as_deref() == Some("P0001") => {
                Err(DataError::Conflict(err.to_string()))
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn list_contribution_receipts(
        &self,
        project_id: &str,
        task_id: &str,
        member_filter: Option<&str>,
        after_receipt_id: Option<&str>,
        limit: i64,
    ) -> Result<ContributionReceiptPage, DataError> {
        let page_size = limit.clamp(1, MAX_PAGE_LIMIT);
        let rows = sqlx::query(&format!(
            "SELECT {RECEIPT_COLUMNS} FROM research_contribution_receipts \
             WHERE project_id = $1 AND task_id = $2 \
               AND ($3::text IS NULL OR member_id = $3) \
               AND ($4::text IS NULL OR receipt_id > $4) \
             ORDER BY receipt_id ASC LIMIT $5"
        ))
        .bind(project_id)
        .bind(task_id)
        .bind(member_filter)
        .bind(after_receipt_id)
        .bind(page_size + 1)
        .fetch_all(self.pool.pool())
        .await?;
        let mut receipts: Vec<_> = rows
            .iter()
            .map(receipt_from_row)
            .collect::<Result<_, _>>()?;
        let has_more = receipts.len() > page_size as usize;
        if has_more {
            receipts.truncate(page_size as usize);
        }
        let next_after_receipt_id = if has_more {
            receipts.last().map(|r| r.receipt_id.clone())
        } else {
            None
        };
        Ok(ContributionReceiptPage {
            receipts,
            has_more,
            next_after_receipt_id,
        })
    }

    async fn create_aux_task(&self, record: &AuxTaskRecord) -> Result<AuxTaskRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let inserted = sqlx::query(&format!(
            "INSERT INTO research_aux_tasks \
             ({AUX_COLUMNS}) VALUES ($1,$2,$3,$4,$5,'open',$6,NULL,NULL,0,NULL,NULL,NULL,NULL,$7,$7) \
             ON CONFLICT (aux_id) DO NOTHING RETURNING {AUX_COLUMNS}"
        ))
        .bind(&record.aux_id)
        .bind(&record.project_id)
        .bind(&record.task_id)
        .bind(&record.kind)
        .bind(&record.input_snapshot)
        .bind(&record.created_by)
        .bind(record.created_at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = inserted else {
            return Err(DataError::Conflict(format!(
                "aux task {} already exists",
                record.aux_id
            )));
        };
        let stored = aux_from_row(&row)?;
        append_aux_event(
            &mut tx,
            &stored.aux_id,
            &stored.created_by,
            "",
            "created",
            0,
            "",
            stored.created_at,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn get_aux_task(&self, aux_id: &str) -> Result<Option<AuxTaskRecord>, DataError> {
        let row = sqlx::query(&format!(
            "SELECT {AUX_COLUMNS} FROM research_aux_tasks WHERE aux_id = $1"
        ))
        .bind(aux_id)
        .fetch_optional(self.pool.pool())
        .await?;
        row.as_ref().map(aux_from_row).transpose()
    }

    async fn list_aux_tasks(
        &self,
        project_id: &str,
        task_id: &str,
        state_filter: Option<&str>,
        limit: i64,
    ) -> Result<Vec<AuxTaskRecord>, DataError> {
        let page = limit.clamp(1, MAX_PAGE_LIMIT);
        let rows = sqlx::query(&format!(
            "SELECT {AUX_COLUMNS} FROM research_aux_tasks \
             WHERE project_id = $1 AND task_id = $2 \
               AND ($3::text IS NULL OR state = $3) \
             ORDER BY aux_id ASC LIMIT $4"
        ))
        .bind(project_id)
        .bind(task_id)
        .bind(state_filter)
        .bind(page)
        .fetch_all(self.pool.pool())
        .await?;
        rows.iter().map(aux_from_row).collect()
    }

    async fn claim_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let expires_at = now + ttl_seconds as f64;
        if !expires_at.is_finite() {
            return Err(DataError::Query(
                "lease expiry overflows finite range".into(),
            ));
        }
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET state = 'claimed', lease_member = $2, lease_instance = $3, \
                 lease_epoch = lease_epoch + 1, lease_expires_at = $4, updated_at = $5 \
             WHERE aux_id = $1 \
               AND (state IN ('open', 'handed_off', 'expired') \
                    OR (state = 'claimed' AND lease_expires_at <= $5)) \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(member)
        .bind(instance_id)
        .bind(expires_at)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = updated else {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM research_aux_tasks WHERE aux_id = $1)",
            )
            .bind(aux_id)
            .fetch_one(&mut *tx)
            .await?;
            if !exists {
                return Err(DataError::NotFound("aux task not found".into()));
            }
            return Err(DataError::Conflict(
                "aux task is already claimed or not claimable".into(),
            ));
        };
        let stored = aux_from_row(&row)?;
        let epoch_i64 = i64_u64(stored.lease_epoch, "lease_epoch")?;
        append_aux_event(
            &mut tx,
            aux_id,
            member,
            instance_id,
            "claimed",
            epoch_i64,
            "",
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn renew_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        ttl_seconds: u64,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let epoch_i64 = i64_u64(lease_epoch, "lease_epoch")?;
        let expires_at = now + ttl_seconds as f64;
        if !expires_at.is_finite() {
            return Err(DataError::Query(
                "lease expiry overflows finite range".into(),
            ));
        }
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET lease_expires_at = $5, updated_at = $6 \
             WHERE aux_id = $1 AND state = 'claimed' \
               AND lease_member = $2 AND lease_instance = $3 \
               AND lease_epoch = $4 AND lease_expires_at > $6 \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(member)
        .bind(instance_id)
        .bind(epoch_i64)
        .bind(expires_at)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = updated else {
            return Err(DataError::Conflict(
                "aux lease is missing, expired, or stale epoch".into(),
            ));
        };
        let stored = aux_from_row(&row)?;
        append_aux_event(
            &mut tx,
            aux_id,
            member,
            instance_id,
            "renewed",
            epoch_i64,
            "",
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn handoff_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let epoch_i64 = i64_u64(lease_epoch, "lease_epoch")?;
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET state = 'handed_off', lease_member = NULL, lease_instance = NULL, \
                 lease_expires_at = NULL, handoff_note = $5, updated_at = $6 \
             WHERE aux_id = $1 AND state = 'claimed' \
               AND lease_member = $2 AND lease_instance = $3 \
               AND lease_epoch = $4 AND lease_expires_at > $6 \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(member)
        .bind(instance_id)
        .bind(epoch_i64)
        .bind(note)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = updated else {
            return Err(DataError::Conflict(
                "aux lease is missing, expired, or stale epoch".into(),
            ));
        };
        let stored = aux_from_row(&row)?;
        append_aux_event(
            &mut tx,
            aux_id,
            member,
            instance_id,
            "handed_off",
            epoch_i64,
            note,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn submit_aux_task(
        &self,
        aux_id: &str,
        member: &str,
        instance_id: &str,
        lease_epoch: u64,
        result: &Value,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let epoch_i64 = i64_u64(lease_epoch, "lease_epoch")?;
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET state = 'submitted', result = $5, updated_at = $6 \
             WHERE aux_id = $1 AND state = 'claimed' \
               AND lease_member = $2 AND lease_instance = $3 \
               AND lease_epoch = $4 AND lease_expires_at > $6 \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(member)
        .bind(instance_id)
        .bind(epoch_i64)
        .bind(result)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = updated else {
            return Err(DataError::Conflict(
                "aux lease is missing, expired, or stale epoch".into(),
            ));
        };
        let stored = aux_from_row(&row)?;
        append_aux_event(
            &mut tx,
            aux_id,
            member,
            instance_id,
            "submitted",
            epoch_i64,
            "",
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn cancel_aux_task(
        &self,
        aux_id: &str,
        actor_member: &str,
        privileged: bool,
        note: &str,
        now: f64,
    ) -> Result<CancelAuxTaskOutcome, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let Some(existing_row) = sqlx::query(&format!(
            "SELECT {AUX_COLUMNS} FROM research_aux_tasks WHERE aux_id = $1 FOR UPDATE"
        ))
        .bind(aux_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(CancelAuxTaskOutcome::NotFound);
        };
        let current = aux_from_row(&existing_row)?;
        let is_creator = current.created_by == actor_member;
        let is_active_lease_holder = current.state == "claimed"
            && current.lease_member.as_deref() == Some(actor_member)
            && current.lease_expires_at.is_some_and(|exp| exp > now);
        if !privileged && !is_creator && !is_active_lease_holder {
            return Ok(CancelAuxTaskOutcome::Forbidden);
        }
        if matches!(current.state.as_str(), "accepted" | "cancelled") {
            return Ok(CancelAuxTaskOutcome::InvalidState);
        }
        let expected_epoch = i64_u64(current.lease_epoch, "lease_epoch")?;
        let Some(row) = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET state = 'cancelled', lease_member = NULL, lease_instance = NULL, \
                 lease_expires_at = NULL, updated_at = $2 \
             WHERE aux_id = $1 AND lease_epoch = $3 \
               AND state NOT IN ('accepted', 'cancelled') \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(now)
        .bind(expected_epoch)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(CancelAuxTaskOutcome::InvalidState);
        };
        let stored = aux_from_row(&row)?;
        let epoch_i64 = i64_u64(stored.lease_epoch, "lease_epoch")?;
        append_aux_event(
            &mut tx,
            aux_id,
            actor_member,
            "",
            "cancelled",
            epoch_i64,
            note,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(CancelAuxTaskOutcome::Cancelled(stored))
    }

    async fn accept_aux_task(
        &self,
        aux_id: &str,
        reviewer_member: &str,
        note: &str,
        now: f64,
    ) -> Result<AuxTaskRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let updated = sqlx::query(&format!(
            "UPDATE research_aux_tasks \
             SET state = 'accepted', reviewer_member = $2, updated_at = $3 \
             WHERE aux_id = $1 AND state = 'submitted' \
               AND lease_member IS NOT NULL AND lease_member <> $2 \
             RETURNING {AUX_COLUMNS}"
        ))
        .bind(aux_id)
        .bind(reviewer_member)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = updated else {
            return Err(DataError::Conflict(
                "aux task must be submitted by another member before acceptance".into(),
            ));
        };
        let stored = aux_from_row(&row)?;
        let epoch_i64 = i64_u64(stored.lease_epoch, "lease_epoch")?;
        append_aux_event(
            &mut tx,
            aux_id,
            reviewer_member,
            "",
            "accepted",
            epoch_i64,
            note,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    async fn subscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(ProjectSubscriptionRecord, bool), DataError> {
        let inserted = sqlx::query(
            "INSERT INTO research_project_subscriptions (project_id, member_id, created_at) \
             VALUES ($1,$2,$3) ON CONFLICT (project_id, member_id) DO NOTHING \
             RETURNING project_id, member_id, created_at",
        )
        .bind(project_id)
        .bind(member_id)
        .bind(now)
        .fetch_optional(self.pool.pool())
        .await?;
        if let Some(row) = inserted {
            return Ok((
                ProjectSubscriptionRecord {
                    project_id: row.try_get("project_id")?,
                    member_id: row.try_get("member_id")?,
                    created_at: row.try_get("created_at")?,
                },
                true,
            ));
        }
        let row = sqlx::query(
            "SELECT project_id, member_id, created_at FROM research_project_subscriptions \
             WHERE project_id = $1 AND member_id = $2",
        )
        .bind(project_id)
        .bind(member_id)
        .fetch_one(self.pool.pool())
        .await?;
        Ok((
            ProjectSubscriptionRecord {
                project_id: row.try_get("project_id")?,
                member_id: row.try_get("member_id")?,
                created_at: row.try_get("created_at")?,
            },
            false,
        ))
    }

    async fn unsubscribe_project(
        &self,
        project_id: &str,
        member_id: &str,
    ) -> Result<bool, DataError> {
        let res = sqlx::query(
            "DELETE FROM research_project_subscriptions WHERE project_id = $1 AND member_id = $2",
        )
        .bind(project_id)
        .bind(member_id)
        .execute(self.pool.pool())
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_subscriptions(
        &self,
        member_id: &str,
    ) -> Result<Vec<ProjectSubscriptionRecord>, DataError> {
        let rows = sqlx::query(
            "SELECT project_id, member_id, created_at FROM research_project_subscriptions \
             WHERE member_id = $1 ORDER BY project_id ASC",
        )
        .bind(member_id)
        .fetch_all(self.pool.pool())
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(ProjectSubscriptionRecord {
                project_id: row.try_get("project_id")?,
                member_id: row.try_get("member_id")?,
                created_at: row.try_get("created_at")?,
            });
        }
        Ok(out)
    }

    async fn ingest_inbox_items(
        &self,
        project_id: &str,
        task_id: &str,
        recipient_member: &str,
        recipient_instance: &str,
        events: &[InboxEventInput],
        now: f64,
    ) -> Result<usize, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let mut added = 0usize;
        for ev in events {
            let ev_id = i64_u64(ev.event_id, "event_id")?;
            let wid = ev.work_id.map(|w| i64_u64(w, "work_id")).transpose()?;
            let res = sqlx::query(
                "INSERT INTO research_inbox_items \
                 (project_id, task_id, recipient_member, recipient_instance, event_id, work_id, \
                  kind, payload, status, due_at, created_at, updated_at) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'pending',$9,$10,$10) \
                 ON CONFLICT (recipient_member, recipient_instance, event_id) DO NOTHING",
            )
            .bind(project_id)
            .bind(task_id)
            .bind(recipient_member)
            .bind(recipient_instance)
            .bind(ev_id)
            .bind(wid)
            .bind(&ev.kind)
            .bind(&ev.payload)
            .bind(ev.due_at)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            added += res.rows_affected() as usize;
        }
        tx.commit().await?;
        Ok(added)
    }

    async fn list_inbox_items(
        &self,
        recipient_member: &str,
        recipient_instance: &str,
        after_inbox_id: i64,
        limit: i64,
    ) -> Result<InboxPage, DataError> {
        let page_size = limit.clamp(1, MAX_PAGE_LIMIT);
        let rows = sqlx::query(&format!(
            "SELECT {INBOX_COLUMNS} FROM research_inbox_items \
             WHERE recipient_member = $1 AND recipient_instance = $2 \
               AND inbox_id > $3 \
             ORDER BY inbox_id ASC LIMIT $4"
        ))
        .bind(recipient_member)
        .bind(recipient_instance)
        .bind(after_inbox_id.max(0))
        .bind(page_size + 1)
        .fetch_all(self.pool.pool())
        .await?;
        let mut items: Vec<_> = rows.iter().map(inbox_from_row).collect::<Result<_, _>>()?;
        let has_more = items.len() > page_size as usize;
        if has_more {
            items.truncate(page_size as usize);
        }
        let next_after_inbox_id = if has_more {
            items.last().map(|i| i.inbox_id)
        } else {
            None
        };
        Ok(InboxPage {
            items,
            has_more,
            next_after_inbox_id,
        })
    }

    async fn ack_inbox_item(
        &self,
        inbox_id: i64,
        recipient_member: &str,
        recipient_instance: &str,
        action: &str,
        now: f64,
    ) -> Result<bool, DataError> {
        let res = sqlx::query(
            "UPDATE research_inbox_items \
             SET status = $4, updated_at = $5 \
             WHERE inbox_id = $1 AND recipient_member = $2 AND recipient_instance = $3 \
               AND status IN ('pending', 'fetched')",
        )
        .bind(inbox_id)
        .bind(recipient_member)
        .bind(recipient_instance)
        .bind(action)
        .bind(now)
        .execute(self.pool.pool())
        .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn escalate_inbox_items(
        &self,
        member_filter: Option<&str>,
        project_filter: Option<&str>,
        now: f64,
    ) -> Result<u64, DataError> {
        let res = sqlx::query(
            "UPDATE research_inbox_items \
             SET status = 'escalated', updated_at = $3 \
             WHERE status IN ('pending', 'fetched') \
               AND due_at IS NOT NULL AND due_at <= $3 \
               AND ($1::text IS NULL OR recipient_member = $1) \
               AND ($2::text IS NULL OR project_id = $2)",
        )
        .bind(member_filter)
        .bind(project_filter)
        .bind(now)
        .execute(self.pool.pool())
        .await?;
        Ok(res.rows_affected())
    }

    async fn upsert_reactivation_suggestion(
        &self,
        suggestion: &ReactivationSuggestion,
        now: f64,
    ) -> Result<UpsertReactivationOutcome, DataError> {
        let change_str = change_kind_str(suggestion.change);
        let payload_val = serde_json::to_value(suggestion)
            .map_err(|e| DataError::Query(format!("serialize suggestion: {e}")))?;
        let mut tx = self.pool.begin_read_write().await?;
        let existing = sqlx::query(
            "SELECT event_id, entry_id, module, change_kind, from_revision, to_revision, payload \
             FROM research_reactivation_suggestions WHERE suggestion_id = $1 FOR UPDATE",
        )
        .bind(&suggestion.suggestion_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            let ev_id: String = row.try_get("event_id")?;
            let entry_id: String = row.try_get("entry_id")?;
            let module: String = row.try_get("module")?;
            let change_kind: String = row.try_get("change_kind")?;
            let from_rev: String = row.try_get("from_revision")?;
            let to_rev: Option<String> = row.try_get("to_revision")?;
            if ev_id != suggestion.event_id
                || entry_id != suggestion.entry_id
                || module != suggestion.module
                || change_kind != change_str
                || from_rev != suggestion.from_revision
                || to_rev != suggestion.to_revision
            {
                return Ok(UpsertReactivationOutcome::MetadataConflict);
            }
            let stored_payload: Value = row.try_get("payload")?;
            let mut stored: ReactivationSuggestion = serde_json::from_value(stored_payload)
                .map_err(|e| DataError::Decode(format!("decode suggestion: {e}")))?;
            let mut added = 0usize;
            let mut by_key: BTreeMap<(String, String, i64, String, String), AffectedResearchRoute> =
                stored
                    .affected_routes
                    .into_iter()
                    .map(|r| {
                        (
                            (
                                r.project_id.clone(),
                                r.task_id.clone(),
                                r.target_version,
                                r.route_id.clone(),
                                r.pinned_revision.clone(),
                            ),
                            r,
                        )
                    })
                    .collect();
            for route in &suggestion.affected_routes {
                let res = sqlx::query(
                    "INSERT INTO research_reactivation_routes \
                     (suggestion_id, project_id, task_id, target_version, route_id, pinned_revision) \
                     VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
                )
                .bind(&suggestion.suggestion_id)
                .bind(&route.project_id)
                .bind(&route.task_id)
                .bind(route.target_version)
                .bind(&route.route_id)
                .bind(&route.pinned_revision)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() > 0 {
                    added += 1;
                }
                by_key
                    .entry((
                        route.project_id.clone(),
                        route.task_id.clone(),
                        route.target_version,
                        route.route_id.clone(),
                        route.pinned_revision.clone(),
                    ))
                    .or_insert_with(|| route.clone());
            }
            if added > 0 {
                stored.affected_routes = by_key.into_values().collect();
                let merged_val = serde_json::to_value(&stored)
                    .map_err(|e| DataError::Query(format!("serialize merged suggestion: {e}")))?;
                sqlx::query(
                    "UPDATE research_reactivation_suggestions SET payload = $2 WHERE suggestion_id = $1",
                )
                .bind(&suggestion.suggestion_id)
                .bind(merged_val)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            return Ok(if added > 0 {
                UpsertReactivationOutcome::Merged {
                    added_routes: added,
                }
            } else {
                UpsertReactivationOutcome::Unchanged
            });
        }
        sqlx::query(
            "INSERT INTO research_reactivation_suggestions \
             (suggestion_id, event_id, entry_id, module, change_kind, from_revision, to_revision, payload, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(&suggestion.suggestion_id)
        .bind(&suggestion.event_id)
        .bind(&suggestion.entry_id)
        .bind(&suggestion.module)
        .bind(change_str)
        .bind(&suggestion.from_revision)
        .bind(&suggestion.to_revision)
        .bind(payload_val)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        for route in &suggestion.affected_routes {
            sqlx::query(
                "INSERT INTO research_reactivation_routes \
                 (suggestion_id, project_id, task_id, target_version, route_id, pinned_revision) \
                 VALUES ($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
            )
            .bind(&suggestion.suggestion_id)
            .bind(&route.project_id)
            .bind(&route.task_id)
            .bind(route.target_version)
            .bind(&route.route_id)
            .bind(&route.pinned_revision)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(UpsertReactivationOutcome::Created)
    }

    async fn list_reactivation_suggestions(
        &self,
        project_id: &str,
        task_id: &str,
        target_version: Option<i64>,
        limit: i64,
    ) -> Result<Vec<ReactivationSuggestion>, DataError> {
        let page = limit.clamp(1, MAX_PAGE_LIMIT);
        let rows = sqlx::query(
            "SELECT DISTINCT s.suggestion_id, s.payload \
             FROM research_reactivation_suggestions s \
             JOIN research_reactivation_routes r ON r.suggestion_id = s.suggestion_id \
             WHERE r.project_id = $1 AND r.task_id = $2 \
               AND ($3::bigint IS NULL OR r.target_version = $3) \
             ORDER BY s.suggestion_id ASC LIMIT $4",
        )
        .bind(project_id)
        .bind(task_id)
        .bind(target_version)
        .bind(page)
        .fetch_all(self.pool.pool())
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let payload: Value = row.try_get("payload")?;
            let suggestion: ReactivationSuggestion = serde_json::from_value(payload)
                .map_err(|e| DataError::Decode(format!("decode suggestion: {e}")))?;
            out.push(suggestion);
        }
        Ok(out)
    }

    async fn summarize_closeout_tasks(
        &self,
        scopes: &[(String, String)],
        member_filter: Option<&str>,
        reviewer_filter: Option<&str>,
    ) -> Result<Vec<CloseoutTaskSummary>, DataError> {
        let mut out = Vec::with_capacity(scopes.len());
        for (project_id, task_id) in scopes {
            let mut item = CloseoutTaskSummary {
                project_id: project_id.clone(),
                task_id: task_id.clone(),
                ..Default::default()
            };
            let d_rows = sqlx::query(
                "SELECT status, count(*)::bigint AS cnt FROM research_closeout_deliveries \
                 WHERE project_id = $1 AND task_id = $2 \
                   AND ($3::text IS NULL OR member_id = $3) \
                 GROUP BY status",
            )
            .bind(project_id)
            .bind(task_id)
            .bind(member_filter)
            .fetch_all(self.pool.pool())
            .await?;
            for row in d_rows {
                let status: String = row.try_get("status")?;
                let cnt = u64_i64(row.try_get("cnt")?, "cnt")?;
                match status.as_str() {
                    "delivered_pending_review" => item.deliveries_pending = cnt,
                    "accepted" => item.deliveries_accepted = cnt,
                    "repair" => item.deliveries_repair = cnt,
                    "disputed" => item.deliveries_disputed = cnt,
                    "retracted" => item.deliveries_retracted = cnt,
                    _ => {}
                }
            }
            let a_rows = sqlx::query(
                "SELECT state, count(*)::bigint AS cnt FROM research_aux_tasks \
                 WHERE project_id = $1 AND task_id = $2 GROUP BY state",
            )
            .bind(project_id)
            .bind(task_id)
            .fetch_all(self.pool.pool())
            .await?;
            for row in a_rows {
                let state: String = row.try_get("state")?;
                let cnt = u64_i64(row.try_get("cnt")?, "cnt")?;
                match state.as_str() {
                    "open" | "handed_off" | "expired" => item.aux_open += cnt,
                    "claimed" => item.aux_claimed += cnt,
                    "submitted" => item.aux_submitted += cnt,
                    _ => {}
                }
            }
            let pending_rev: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint FROM research_closeout_review_assignments a \
                 JOIN research_closeout_deliveries d ON d.delivery_id = a.delivery_id \
                 WHERE d.project_id = $1 AND d.task_id = $2 AND a.status = 'assigned' \
                   AND d.status NOT IN ('accepted', 'retracted') \
                   AND ($3::text IS NULL OR a.reviewer_member = $3)",
            )
            .bind(project_id)
            .bind(task_id)
            .bind(reviewer_filter)
            .fetch_one(self.pool.pool())
            .await?;
            item.pending_reviews = u64_i64(pending_rev, "pending_reviews")?;
            let react_cnt: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT suggestion_id)::bigint FROM research_reactivation_routes \
                 WHERE project_id = $1 AND task_id = $2",
            )
            .bind(project_id)
            .bind(task_id)
            .fetch_one(self.pool.pool())
            .await?;
            item.reactivation_suggestions = u64_i64(react_cnt, "reactivation_suggestions")?;
            out.push(item);
        }
        Ok(out)
    }
}
