//! Phase 3 lock-free-schema proof-graph repository (`pm-data::repo::nodes`).
//!
//! Eliminates the legacy SQLite-inherited schema-wide `pg_advisory_xact_lock(hashtext(current_schema()))`:
//! - Explicit node claims and multi-node mutations lock rows in strictly ascending `node_id` order
//!   (`ORDER BY node_id ASC FOR UPDATE`) to mathematically prevent AB-BA deadlocks.
//! - `claim_next_node` uses `FOR UPDATE OF n SKIP LOCKED` so concurrent provers across tasks never
//!   block each other.
//! - Every lease mutation enforces optimistic CAS fencing on `claimed_by`, `lease_epoch`,
//!   `version`, and `lease_expires_at > now`, backed by `submission_receipts` disconnect replay.

use super::*;
use crate::notify::emit_notify;
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Row};
use std::collections::BTreeSet;

const PAUSED_TAG: &str = "goldbach:catalogue-paused";

#[async_trait]
pub trait NodeWriteRepository: Send + Sync {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError>;

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError>;

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError>;

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError>;

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError>;

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError>;

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError>;

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError>;

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError>;

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError>;

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError>;

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError>;

    /// Acquire row-level `FOR UPDATE` locks in strictly ascending `node_id` order
    /// to eliminate AB-BA deadlocks across concurrent parent/child mutations.
    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError>;
}

fn decode_json_vec(raw: &str) -> Result<Vec<String>, DataError> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw)
        .map_err(|e| DataError::Decode(format!("invalid JSON string list: {e}")))
}

fn decode_claimed_lease(row: &PgRow) -> Result<ClaimedNodeLease, DataError> {
    let imports_raw: String = row.try_get("imports")?;
    let depends_raw: String = row.try_get("depends_on")?;
    Ok(ClaimedNodeLease {
        node_id: row.try_get("node_id")?,
        task_id: row.try_get("task_id")?,
        version: row.try_get("version")?,
        lease_epoch: row.try_get("lease_epoch")?,
        status: row.try_get("status")?,
        claimed_by: row.try_get("claimed_by")?,
        lease_expires_at: row.try_get("lease_expires_at")?,
        initial_activity_deadline_at: row.try_get("initial_activity_deadline_at")?,
        statement: row.try_get("statement")?,
        imports: decode_json_vec(&imports_raw)?,
        depends_on: decode_json_vec(&depends_raw)?,
        draft_checkpoint: row.try_get("draft_checkpoint")?,
        planner_guidance: row.try_get("planner_guidance")?,
        difficulty: row.try_get("difficulty")?,
        min_tier: row.try_get("min_tier")?,
        preferred_tier: row.try_get("preferred_tier")?,
    })
}

async fn current_schedule_policy(
    db: &mut PgConnection,
    now: f64,
) -> Result<SchedulePolicyRecord, DataError> {
    let row = sqlx::query(SELECT_SCHEDULE_NOTICE)
        .bind(now)
        .fetch_optional(db)
        .await?;
    let latest = match row {
        Some(r) => Some(SiteNoticeRecord {
            id: r.try_get("id")?,
            action: r.try_get("action")?,
            task_id: r.try_get("task_id")?,
            deadline: r.try_get("deadline")?,
            expires_at: r.try_get("expires_at")?,
            body: r.try_get("body")?,
            starts_at: r.try_get("starts_at")?,
            ..Default::default()
        }),
        None => None,
    };
    Ok(schedule(latest.as_ref(), now))
}

fn schedule_permits_task(policy: &SchedulePolicyRecord, task_id: &str) -> bool {
    policy.mode == "normal"
        || (policy.mode == "focus" && policy.task_id.as_deref() == Some(task_id))
}

fn capped_expiry(policy: &SchedulePolicyRecord, task_id: &str, raw_expiry: f64) -> f64 {
    match policy.deadline {
        Some(deadline) if !schedule_permits_task(policy, task_id) => raw_expiry.min(deadline),
        _ => raw_expiry,
    }
}

struct ReceiptKey<'a> {
    operation: &'a str,
    member_id: &'a str,
    agent_id: &'a str,
    node_id: &'a str,
    lease_epoch: i32,
    submission_id: &'a str,
}

async fn check_receipt_replay(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
) -> Result<Option<String>, DataError> {
    let row = sqlx::query(SELECT_SUBMISSION_RECEIPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .fetch_optional(db)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_digest: String = row.try_get("request_digest")?;
    if stored_digest != request_digest {
        return Err(DataError::Conflict(
            "submission_id already used with a different request digest".into(),
        ));
    }
    let result_json: String = row.try_get("result_json")?;
    Ok(Some(result_json))
}

async fn insert_receipt(
    db: &mut PgConnection,
    key: &ReceiptKey<'_>,
    request_digest: &str,
    result_json: &str,
) -> Result<(), DataError> {
    sqlx::query(INSERT_SUBMISSION_RECEIPT)
        .bind(key.operation)
        .bind(key.member_id)
        .bind(key.agent_id)
        .bind(key.node_id)
        .bind(key.lease_epoch)
        .bind(key.submission_id)
        .bind(request_digest)
        .bind(result_json)
        .execute(db)
        .await?;
    Ok(())
}

#[async_trait]
impl NodeWriteRepository for PgRepositories {
    async fn claim_node(&self, req: &ClaimNodeRequest) -> Result<ClaimedNodeLease, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let policy = current_schedule_policy(&mut tx, req.now).await?;

        // Lock ONLY the target node row (no global schema advisory lock).
        let row = sqlx::query(LOCK_NODE_WITH_TASK)
            .bind(&req.node_id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        };

        let task_id: String = row.try_get("task_id")?;
        let task_status: String = row.try_get("task_status")?;
        let dispatch_enabled: i32 = row.try_get("dispatch_enabled")?;
        let task_tags_raw: String = row.try_get("task_tags")?;
        let task_tags = decode_json_vec(&task_tags_raw)?;
        let node_status: String = row.try_get("status")?;
        let dispatch_paused: i32 = row.try_get("dispatch_paused")?;
        let version: i32 = row.try_get("version")?;
        let lease_epoch: i32 = row.try_get("lease_epoch")?;
        let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
        let depends_raw: String = row.try_get("depends_on")?;
        let depends_on = decode_json_vec(&depends_raw)?;

        if !schedule_permits_task(&policy, &task_id) {
            return Err(DataError::Conflict(format!(
                "dispatch is restricted by schedule mode '{}'",
                policy.mode
            )));
        }
        if task_status != "ACTIVE"
            || dispatch_enabled == 0
            || task_tags.iter().any(|t| t == PAUSED_TAG)
        {
            return Err(DataError::Conflict(
                "task dispatch is disabled or paused".into(),
            ));
        }
        if dispatch_paused != 0 {
            return Err(DataError::Conflict("node dispatch is paused".into()));
        }

        let expired_lease =
            node_status == "LEASED" && lease_expires_at.is_some_and(|exp| exp <= req.now);
        if node_status != "OPEN" && !expired_lease {
            return Err(DataError::Conflict(format!(
                "node {} is not claimable (status={})",
                req.node_id, node_status
            )));
        }

        let has_active_child: bool = sqlx::query_scalar(HAS_ACTIVE_CHILD)
            .bind(&req.node_id)
            .fetch_one(&mut *tx)
            .await?;
        if has_active_child {
            return Err(DataError::Conflict(
                "parent node with active children cannot be claimed".into(),
            ));
        }

        if !depends_on.is_empty() {
            let unverified_deps: i64 = sqlx::query_scalar(COUNT_UNSATISFIED_DEPS)
                .bind(&depends_on)
                .fetch_one(&mut *tx)
                .await?;
            if unverified_deps > 0 {
                return Err(DataError::Conflict(
                    "node dependencies are not yet verified or decomposed".into(),
                ));
            }
        }

        if expired_lease {
            sqlx::query(EXPIRE_ACTIVE_SESSION_FOR_NODE)
                .bind(req.now)
                .bind(&req.node_id)
                .bind(lease_epoch)
                .execute(&mut *tx)
                .await?;
        }

        let next_expiry = capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds);
        let init_deadline = (req.now + req.initial_activity_ttl_seconds).min(next_expiry);

        let updated = sqlx::query(CAS_CLAIM_NODE)
            .bind(&req.agent_id)
            .bind(&req.model_id)
            .bind(&req.model_family)
            .bind(&req.harness)
            .bind(&req.harness_version)
            .bind(next_expiry)
            .bind(init_deadline)
            .bind(&req.node_id)
            .bind(version)
            .bind(lease_epoch)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(claimed_row) = updated else {
            return Err(DataError::Conflict(
                "concurrent modification on target node".into(),
            ));
        };
        let lease = decode_claimed_lease(&claimed_row)?;

        sqlx::query(INSERT_CONTRIBUTION_SESSION)
            .bind(&lease.task_id)
            .bind(&lease.node_id)
            .bind(lease.version)
            .bind(lease.lease_epoch)
            .bind(&req.agent_id)
            .bind(&req.member_key)
            .bind(&req.model_id)
            .bind(&req.model_family)
            .bind(&req.harness)
            .bind(&req.harness_version)
            .bind(req.now)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("node_claimed:{}", lease.node_id),
        )
        .await?;
        tx.commit().await?;
        Ok(lease)
    }

    async fn claim_next_node(
        &self,
        req: &ClaimNextNodeRequest,
    ) -> Result<Option<ClaimedNodeLease>, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let policy = current_schedule_policy(&mut tx, req.now).await?;
        if policy.mode == "pause" {
            tx.commit().await?;
            return Ok(None);
        }
        let effective_task_id = if policy.mode == "focus" {
            match (&req.task_id, &policy.task_id) {
                (Some(wanted), Some(focused)) if wanted != focused => {
                    tx.commit().await?;
                    return Ok(None);
                }
                (_, Some(focused)) => Some(focused.clone()),
                _ => req.task_id.clone(),
            }
        } else {
            req.task_id.clone()
        };

        let next_expiry = req.now + req.lease_ttl_seconds;
        let init_deadline = (req.now + req.initial_activity_ttl_seconds).min(next_expiry);

        let row = sqlx::query(CLAIM_NEXT_NODE_SKIP_LOCKED)
            .bind(&effective_task_id)
            .bind(PAUSED_TAG)
            .bind(req.allowed_tiers.as_slice())
            .bind(&req.agent_id)
            .bind(&req.model_id)
            .bind(&req.model_family)
            .bind(&req.harness)
            .bind(&req.harness_version)
            .bind(next_expiry)
            .bind(init_deadline)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let lease = decode_claimed_lease(&row)?;

        sqlx::query(INSERT_CONTRIBUTION_SESSION)
            .bind(&lease.task_id)
            .bind(&lease.node_id)
            .bind(lease.version)
            .bind(lease.lease_epoch)
            .bind(&req.agent_id)
            .bind(&req.member_key)
            .bind(&req.model_id)
            .bind(&req.model_family)
            .bind(&req.harness)
            .bind(&req.harness_version)
            .bind(req.now)
            .execute(&mut *tx)
            .await?;

        emit_notify(
            &mut tx,
            &self.notify_channel,
            &format!("node_claimed:{}", lease.node_id),
        )
        .await?;
        tx.commit().await?;
        Ok(Some(lease))
    }

    async fn renew_lease(&self, req: &RenewLeaseRequest) -> Result<LeaseStatusRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let policy = current_schedule_policy(&mut tx, req.now).await?;

        let existing = sqlx::query(
            "SELECT task_id, lease_expires_at, initial_activity_deadline_at
             FROM nodes WHERE node_id = $1 FOR UPDATE",
        )
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(existing) = existing else {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        };
        let task_id: String = existing.try_get("task_id")?;
        let initial_deadline: Option<f64> = existing.try_get("initial_activity_deadline_at")?;
        let mut next_expiry = capped_expiry(&policy, &task_id, req.now + req.lease_ttl_seconds);
        if let Some(init_dl) = initial_deadline {
            next_expiry = next_expiry.min(init_dl);
        }

        let updated = sqlx::query(CAS_RENEW_LEASE)
            .bind(next_expiry)
            .bind(&req.node_id)
            .bind(&req.agent_id)
            .bind(req.now)
            .bind(req.lease_epoch)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = updated else {
            return Err(DataError::Conflict("stale or expired node lease".into()));
        };

        let lease_epoch: i32 = row.try_get("lease_epoch")?;
        let version: i32 = row.try_get("version")?;
        let final_expiry: f64 = row.try_get("lease_expires_at")?;
        let init_after: Option<f64> = row.try_get("initial_activity_deadline_at")?;

        sqlx::query(TOUCH_SESSION_ACTIVITY)
            .bind(req.now)
            .bind(&req.node_id)
            .bind(lease_epoch)
            .execute(&mut *tx)
            .await?;

        let attempt = sqlx::query(SELECT_LATEST_SUBMISSION_ATTEMPT)
            .bind(&req.node_id)
            .bind(&req.agent_id)
            .fetch_optional(&mut *tx)
            .await?;
        let (latest_state, latest_error) = match attempt {
            Some(a) => (Some(a.try_get("state")?), Some(a.try_get("error")?)),
            None => (None, None),
        };

        tx.commit().await?;
        Ok(LeaseStatusRecord {
            node_id: req.node_id.clone(),
            task_id,
            status: "LEASED".into(),
            version,
            lease_epoch,
            claimed_by: Some(req.agent_id.clone()),
            lease_expires_at: Some(final_expiry),
            remaining_seconds: (final_expiry - req.now).max(0.0),
            initial_activity_deadline_at: init_after,
            latest_submission_state: latest_state,
            latest_submission_error: latest_error,
        })
    }

    async fn get_lease_status(
        &self,
        node_id: &str,
        agent_id: Option<&str>,
        now: f64,
    ) -> Result<Option<LeaseStatusRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let row = sqlx::query(
            "SELECT task_id, status, version, lease_epoch, claimed_by,
                    lease_expires_at, initial_activity_deadline_at
             FROM nodes WHERE node_id = $1",
        )
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let status: String = row.try_get("status")?;
        let claimed_by: Option<String> = row.try_get("claimed_by")?;
        let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;
        let effective_leased = status == "LEASED" && lease_expires_at.is_some_and(|e| e > now);
        let remaining = if effective_leased {
            (lease_expires_at.unwrap_or(now) - now).max(0.0)
        } else {
            0.0
        };

        let lookup_agent = agent_id.or(claimed_by.as_deref());
        let (latest_state, latest_error) = if let Some(agent) = lookup_agent {
            match sqlx::query(SELECT_LATEST_SUBMISSION_ATTEMPT)
                .bind(node_id)
                .bind(agent)
                .fetch_optional(&mut *tx)
                .await?
            {
                Some(a) => (Some(a.try_get("state")?), Some(a.try_get("error")?)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        tx.commit().await?;
        Ok(Some(LeaseStatusRecord {
            node_id: node_id.to_string(),
            task_id: row.try_get("task_id")?,
            status: if status == "LEASED" && !effective_leased {
                "OPEN".into()
            } else {
                status
            },
            version: row.try_get("version")?,
            lease_epoch: row.try_get("lease_epoch")?,
            claimed_by: if effective_leased { claimed_by } else { None },
            lease_expires_at: if effective_leased {
                lease_expires_at
            } else {
                None
            },
            remaining_seconds: remaining,
            initial_activity_deadline_at: if effective_leased {
                row.try_get("initial_activity_deadline_at")?
            } else {
                None
            },
            latest_submission_state: latest_state,
            latest_submission_error: latest_error,
        }))
    }

    async fn list_open_nodes(
        &self,
        task_id: &str,
        now: f64,
    ) -> Result<Vec<OpenNodeItem>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(SELECT_OPEN_NODES_BY_TASK)
            .bind(task_id)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                let deps_raw: String = r.try_get("depends_on")?;
                Ok(OpenNodeItem {
                    node_id: r.try_get("node_id")?,
                    task_id: r.try_get("task_id")?,
                    version: r.try_get("version")?,
                    statement: r.try_get("statement")?,
                    difficulty: r.try_get("difficulty")?,
                    min_tier: r.try_get("min_tier")?,
                    preferred_tier: r.try_get("preferred_tier")?,
                    depends_on: decode_json_vec(&deps_raw)?,
                    planner_guidance: r.try_get("planner_guidance")?,
                })
            })
            .collect()
    }

    async fn list_active_leases(
        &self,
        member_key: &str,
        now: f64,
    ) -> Result<Vec<MemberLeaseItem>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let prefix = format!("{member_key}:%");
        let rows = sqlx::query(SELECT_MEMBER_ACTIVE_LEASES)
            .bind(member_key)
            .bind(&prefix)
            .bind(now)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                let expires: f64 = r.try_get("lease_expires_at")?;
                Ok(MemberLeaseItem {
                    node_id: r.try_get("node_id")?,
                    task_id: r.try_get("task_id")?,
                    lease_epoch: r.try_get("lease_epoch")?,
                    claimed_by: r.try_get("claimed_by")?,
                    lease_expires_at: expires,
                    remaining_seconds: (expires - now).max(0.0),
                })
            })
            .collect()
    }

    async fn save_checkpoint(
        &self,
        req: &SaveCheckpointRequest,
    ) -> Result<SaveCheckpointOutcome, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        // Lock the target node row first to serialize retries against original execution.
        let row = sqlx::query(
            "SELECT status, version, lease_epoch, claimed_by, lease_expires_at
             FROM nodes WHERE node_id = $1 FOR UPDATE",
        )
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        };

        let status: String = row.try_get("status")?;
        let version: i32 = row.try_get("version")?;
        let current_epoch: i32 = row.try_get("lease_epoch")?;
        let claimed_by: Option<String> = row.try_get("claimed_by")?;
        let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

        // Check disconnect-replay receipt BEFORE lease status check so a released retry replays cleanly.
        if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
            let receipt_key = ReceiptKey {
                operation: "save_checkpoint",
                member_id: &req.member_key,
                agent_id: &req.agent_id,
                node_id: &req.node_id,
                lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
                submission_id: sub_id,
            };
            if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
                let mut replayed: SaveCheckpointOutcome = serde_json::from_str(&cached_json)
                    .map_err(|e| DataError::Decode(format!("corrupt checkpoint receipt: {e}")))?;
                replayed.replayed = true;
                tx.commit().await?;
                return Ok(replayed);
            }
        }

        if status != "LEASED"
            || claimed_by.as_deref() != Some(req.agent_id.as_str())
            || !lease_expires_at.is_some_and(|exp| exp > req.now)
            || req.lease_epoch.is_some_and(|e| e != current_epoch)
            || req.expected_version.is_some_and(|v| v != version)
        {
            return Err(DataError::Conflict(
                "stale, expired, or mismatched lease for save_checkpoint".into(),
            ));
        }

        let draft =
            (!req.checkpoint_code.trim().is_empty()).then_some(req.checkpoint_code.as_str());
        if req.release {
            // Do NOT clear budget columns manually: `clear_participant_budget` trigger handles them.
            sqlx::query(SAVE_CHECKPOINT_AND_RELEASE)
                .bind(draft)
                .bind(&req.node_id)
                .bind(current_epoch)
                .bind(version)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(SAVE_CHECKPOINT_KEEP_LEASE)
                .bind(draft)
                .bind(&req.node_id)
                .bind(current_epoch)
                .bind(version)
                .execute(&mut *tx)
                .await?;
        }

        let total_tokens = req
            .input_tokens
            .max(0)
            .saturating_add(req.output_tokens.max(0));
        if req.release {
            sqlx::query(CLOSE_SESSION_ON_CHECKPOINT_RELEASE)
                .bind(req.now)
                .bind(req.input_tokens.max(0))
                .bind(req.output_tokens.max(0))
                .bind(total_tokens)
                .bind(&req.node_id)
                .bind(current_epoch)
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query(UPDATE_SESSION_ON_CHECKPOINT)
                .bind(req.now)
                .bind(req.input_tokens.max(0))
                .bind(req.output_tokens.max(0))
                .bind(total_tokens)
                .bind(&req.node_id)
                .bind(current_epoch)
                .execute(&mut *tx)
                .await?;
        }

        let outcome = SaveCheckpointOutcome {
            node_id: req.node_id.clone(),
            lease_epoch: current_epoch,
            version,
            status: if req.release {
                "OPEN".into()
            } else {
                "LEASED".into()
            },
            released: req.release,
            replayed: false,
            saved_at: req.now,
        };

        if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
            let encoded = serde_json::to_string(&outcome)
                .map_err(|e| DataError::Decode(format!("encode checkpoint receipt: {e}")))?;
            let receipt_key = ReceiptKey {
                operation: "save_checkpoint",
                member_id: &req.member_key,
                agent_id: &req.agent_id,
                node_id: &req.node_id,
                lease_epoch: current_epoch,
                submission_id: sub_id,
            };
            insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
        }

        tx.commit().await?;
        Ok(outcome)
    }

    async fn report_failure(
        &self,
        req: &ReportFailureRequest,
    ) -> Result<ReportFailureOutcome, DataError> {
        let mut tx = self.pool.begin_read_write().await?;

        let row = sqlx::query(
            "SELECT status, version, lease_epoch, claimed_by, lease_expires_at
             FROM nodes WHERE node_id = $1 FOR UPDATE",
        )
        .bind(&req.node_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(DataError::NotFound(format!("node {}", req.node_id)));
        };

        let status: String = row.try_get("status")?;
        let version: i32 = row.try_get("version")?;
        let current_epoch: i32 = row.try_get("lease_epoch")?;
        let claimed_by: Option<String> = row.try_get("claimed_by")?;
        let lease_expires_at: Option<f64> = row.try_get("lease_expires_at")?;

        if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
            let receipt_key = ReceiptKey {
                operation: "report_failure",
                member_id: &req.member_key,
                agent_id: &req.agent_id,
                node_id: &req.node_id,
                lease_epoch: req.lease_epoch.unwrap_or(current_epoch),
                submission_id: sub_id,
            };
            if let Some(cached_json) = check_receipt_replay(&mut tx, &receipt_key, digest).await? {
                let mut replayed: ReportFailureOutcome = serde_json::from_str(&cached_json)
                    .map_err(|e| DataError::Decode(format!("corrupt failure receipt: {e}")))?;
                replayed.replayed = true;
                tx.commit().await?;
                return Ok(replayed);
            }
        }

        if status != "LEASED"
            || claimed_by.as_deref() != Some(req.agent_id.as_str())
            || !lease_expires_at.is_some_and(|exp| exp > req.now)
            || req.lease_epoch.is_some_and(|e| e != current_epoch)
            || req.expected_version.is_some_and(|v| v != version)
        {
            return Err(DataError::Conflict(
                "stale, expired, or mismatched lease for report_failure".into(),
            ));
        }

        let failure_id: i64 = sqlx::query_scalar(INSERT_NEGATIVE_CACHE)
            .bind(&req.node_id)
            .bind(version)
            .bind(&req.failure_class)
            .bind(&req.strategy_fingerprint)
            .bind(&req.tried_approach)
            .bind(&req.lean_error_digest)
            .bind(&req.verifiable_fact)
            .bind(&req.recommended_action)
            .bind(&req.member_key)
            .bind(&req.model_family)
            .bind(&req.compiler_fact)
            .bind(&req.compiler_digest)
            .fetch_one(&mut *tx)
            .await?;

        if req.release {
            sqlx::query(RELEASE_NODE_TO_OPEN)
                .bind(&req.node_id)
                .bind(current_epoch)
                .bind(version)
                .execute(&mut *tx)
                .await?;
            sqlx::query(CLOSE_SESSION_ON_FAILURE)
                .bind(req.now)
                .bind(&req.node_id)
                .bind(current_epoch)
                .execute(&mut *tx)
                .await?;
        }

        let outcome = ReportFailureOutcome {
            failure_id,
            node_id: req.node_id.clone(),
            version,
            lease_epoch: current_epoch,
            status: if req.release {
                "OPEN".into()
            } else {
                "LEASED".into()
            },
            released: req.release,
            replayed: false,
        };

        if let (Some(sub_id), Some(digest)) = (&req.submission_id, &req.request_digest) {
            let encoded = serde_json::to_string(&outcome)
                .map_err(|e| DataError::Decode(format!("encode failure receipt: {e}")))?;
            let receipt_key = ReceiptKey {
                operation: "report_failure",
                member_id: &req.member_key,
                agent_id: &req.agent_id,
                node_id: &req.node_id,
                lease_epoch: current_epoch,
                submission_id: sub_id,
            };
            insert_receipt(&mut tx, &receipt_key, digest, &encoded).await?;
        }

        tx.commit().await?;
        Ok(outcome)
    }

    async fn record_or_replay_submission_receipt(
        &self,
        key: &SubmissionReceiptKey,
        request_digest: &str,
        result_json: &str,
    ) -> Result<SubmissionReceiptOutcome, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let inserted = sqlx::query(INSERT_SUBMISSION_RECEIPT)
            .bind(&key.operation)
            .bind(&key.member_id)
            .bind(&key.agent_id)
            .bind(&key.node_id)
            .bind(key.lease_epoch)
            .bind(&key.submission_id)
            .bind(request_digest)
            .bind(result_json)
            .execute(&mut *tx)
            .await?;
        if inserted.rows_affected() == 1 {
            tx.commit().await?;
            return Ok(SubmissionReceiptOutcome::Recorded);
        }

        let receipt_key = ReceiptKey {
            operation: &key.operation,
            member_id: &key.member_id,
            agent_id: &key.agent_id,
            node_id: &key.node_id,
            lease_epoch: key.lease_epoch,
            submission_id: &key.submission_id,
        };
        let cached = check_receipt_replay(&mut tx, &receipt_key, request_digest)
            .await?
            .ok_or_else(|| DataError::Conflict("submission receipt disappeared".into()))?;
        tx.commit().await?;
        Ok(SubmissionReceiptOutcome::Replayed(cached))
    }

    async fn post_note(&self, req: &PostNoteRequest) -> Result<TaskNoteRecord, DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let task_exists: Option<i32> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE task_id = $1")
            .bind(&req.task_id)
            .fetch_optional(&mut *tx)
            .await?;
        if task_exists.is_none() {
            return Err(DataError::NotFound(format!("task {}", req.task_id)));
        }
        let note_id: i64 = sqlx::query_scalar(INSERT_TASK_NOTE)
            .bind(&req.task_id)
            .bind(&req.node_id)
            .bind(&req.author_member)
            .bind(&req.author_role)
            .bind(&req.kind)
            .bind(&req.authority)
            .bind(&req.content)
            .bind(req.now)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(TaskNoteRecord {
            note_id,
            task_id: req.task_id.clone(),
            node_id: req.node_id.clone(),
            author_member: req.author_member.clone(),
            author_role: req.author_role.clone(),
            kind: req.kind.clone(),
            authority: req.authority.clone(),
            content: req.content.clone(),
            created_at: req.now,
        })
    }

    async fn list_notes(&self, query: &ListNotesQuery) -> Result<Vec<TaskNoteRecord>, DataError> {
        let mut tx = self.pool.begin_read_only().await?;
        let rows = sqlx::query(SELECT_TASK_NOTES)
            .bind(&query.task_id)
            .bind(&query.node_id)
            .bind(&query.kind)
            .bind(query.after_note_id)
            .bind(query.limit.clamp(1, 200))
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        rows.iter()
            .map(|r| {
                Ok(TaskNoteRecord {
                    note_id: r.try_get("note_id")?,
                    task_id: r.try_get("task_id")?,
                    node_id: r.try_get("node_id")?,
                    author_member: r.try_get("author_member")?,
                    author_role: r.try_get("author_role")?,
                    kind: r.try_get("kind")?,
                    authority: r.try_get("authority")?,
                    content: r.try_get("content")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    async fn report_presence(&self, req: &ReportPresenceRequest) -> Result<(), DataError> {
        let mut tx = self.pool.begin_read_write().await?;
        let roles_json = serde_json::to_string(&req.roles)
            .map_err(|e| DataError::Decode(format!("encode roles: {e}")))?;
        sqlx::query(UPSERT_MEMBER_PRESENCE)
            .bind(&req.member_key)
            .bind(&req.role)
            .bind(&roles_json)
            .bind(&req.harness)
            .bind(&req.model_id)
            .bind(req.now)
            .bind(&req.last_action)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn lock_nodes_ascending(
        &self,
        node_ids: &[String],
    ) -> Result<Vec<LockedNodeSnapshot>, DataError> {
        let ordered: Vec<String> = node_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if ordered.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin_read_write().await?;
        let rows = sqlx::query(LOCK_NODES_ASCENDING)
            .bind(ordered.as_slice())
            .fetch_all(&mut *tx)
            .await?;
        let snapshots: Vec<LockedNodeSnapshot> = rows
            .iter()
            .map(|r| {
                Ok(LockedNodeSnapshot {
                    node_id: r.try_get("node_id")?,
                    task_id: r.try_get("task_id")?,
                    status: r.try_get("status")?,
                    version: r.try_get("version")?,
                    lease_epoch: r.try_get("lease_epoch")?,
                    claimed_by: r.try_get("claimed_by")?,
                })
            })
            .collect::<Result<_, DataError>>()?;
        tx.commit().await?;
        Ok(snapshots)
    }
}

const SELECT_SCHEDULE_NOTICE: &str = "
SELECT id, action, task_id, deadline, expires_at, body, starts_at
FROM global_notices
WHERE action <> 'inform' AND starts_at <= $1
ORDER BY id DESC
LIMIT 1";

const LOCK_NODE_WITH_TASK: &str = "
SELECT n.node_id, n.task_id, n.status, n.dispatch_paused, n.version, n.lease_epoch,
       n.lease_expires_at, n.depends_on,
       t.status AS task_status, t.dispatch_enabled, t.tags AS task_tags
FROM nodes n
JOIN tasks t USING(task_id)
WHERE n.node_id = $1
FOR UPDATE OF n";

const HAS_ACTIVE_CHILD: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE parent_node_id = $1 AND status <> 'PRUNED'
)";

const COUNT_UNSATISFIED_DEPS: &str = "
SELECT COUNT(*)
FROM unnest($1::text[]) AS dep(dep_id)
LEFT JOIN nodes n ON n.node_id = dep.dep_id
WHERE n.node_id IS NULL OR n.status NOT IN ('VERIFIED', 'DECOMPOSED')";

const EXPIRE_ACTIVE_SESSION_FOR_NODE: &str = "
UPDATE contribution_sessions
SET outcome = 'EXPIRED',
    ended_at = $1,
    active_seconds = GREATEST(0.0, last_activity_at - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

const CAS_CLAIM_NODE: &str = "
UPDATE nodes
SET status = 'LEASED',
    claimed_by = $1,
    model_id = $2,
    model_family = $3,
    harness = $4,
    harness_version = $5,
    lease_expires_at = $6,
    initial_activity_deadline_at = $7,
    lease_epoch = lease_epoch + 1
WHERE node_id = $8
  AND version = $9
  AND lease_epoch = $10
RETURNING node_id, task_id, version, lease_epoch, status, claimed_by,
          lease_expires_at, initial_activity_deadline_at, statement, imports,
          depends_on, draft_checkpoint, planner_guidance, difficulty,
          min_tier, preferred_tier";

const CLAIM_NEXT_NODE_SKIP_LOCKED: &str = "
WITH candidate AS (
    SELECT n.node_id
    FROM nodes n
    JOIN tasks t USING(task_id)
    WHERE t.status = 'ACTIVE'
      AND t.dispatch_enabled = 1
      AND NOT (t.tags::jsonb ? $2)
      AND ($1::text IS NULL OR n.task_id = $1)
      AND n.status = 'OPEN'
      AND n.dispatch_paused = 0
      AND (
          cardinality($3::text[]) = 0
          OR n.min_tier IS NULL
          OR n.min_tier = ANY($3)
      )
      AND NOT EXISTS (
          SELECT 1 FROM nodes c
          WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
      )
      AND NOT EXISTS (
          SELECT 1
          FROM jsonb_array_elements_text(n.depends_on::jsonb) AS dep(dep_id)
          LEFT JOIN nodes dn ON dn.node_id = dep.dep_id
          WHERE dn.node_id IS NULL OR dn.status NOT IN ('VERIFIED', 'DECOMPOSED')
      )
    ORDER BY t.priority DESC, n.seq ASC
    FOR UPDATE OF n SKIP LOCKED
    LIMIT 1
)
UPDATE nodes n
SET status = 'LEASED',
    claimed_by = $4,
    model_id = $5,
    model_family = $6,
    harness = $7,
    harness_version = $8,
    lease_expires_at = $9,
    initial_activity_deadline_at = $10,
    lease_epoch = n.lease_epoch + 1
FROM candidate
WHERE n.node_id = candidate.node_id
RETURNING n.node_id, n.task_id, n.version, n.lease_epoch, n.status, n.claimed_by,
          n.lease_expires_at, n.initial_activity_deadline_at, n.statement, n.imports,
          n.depends_on, n.draft_checkpoint, n.planner_guidance, n.difficulty,
          n.min_tier, n.preferred_tier";

const INSERT_CONTRIBUTION_SESSION: &str = "
INSERT INTO contribution_sessions(
    task_id, node_id, node_version, lease_epoch, agent_id, member_key,
    model_id, model_family, harness, harness_version, started_at, last_activity_at, outcome
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $11, 'ACTIVE')";

const CAS_RENEW_LEASE: &str = "
UPDATE nodes
SET lease_expires_at = $1
WHERE node_id = $2
  AND status = 'LEASED'
  AND claimed_by = $3
  AND lease_expires_at > $4
  AND ($5::int IS NULL OR lease_epoch = $5)
RETURNING version, lease_epoch, lease_expires_at, initial_activity_deadline_at";

const TOUCH_SESSION_ACTIVITY: &str = "
UPDATE contribution_sessions
SET last_activity_at = GREATEST(last_activity_at, $1)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

const SELECT_LATEST_SUBMISSION_ATTEMPT: &str = "
SELECT state, error
FROM submission_attempts
WHERE node_id = $1 AND agent_id = $2
ORDER BY updated_at DESC, seq DESC
LIMIT 1";

const SELECT_OPEN_NODES_BY_TASK: &str = "
SELECT n.node_id, n.task_id, n.version, n.statement, n.difficulty,
       n.min_tier, n.preferred_tier, n.depends_on, n.planner_guidance
FROM nodes n
WHERE n.task_id = $1
  AND n.dispatch_paused = 0
  AND (n.status = 'OPEN' OR (n.status = 'LEASED' AND n.lease_expires_at <= $2))
  AND NOT EXISTS (
      SELECT 1 FROM nodes c
      WHERE c.parent_node_id = n.node_id AND c.status <> 'PRUNED'
  )
ORDER BY n.seq ASC";

const SELECT_MEMBER_ACTIVE_LEASES: &str = "
SELECT node_id, task_id, lease_epoch, claimed_by, lease_expires_at
FROM nodes
WHERE status = 'LEASED'
  AND lease_expires_at > $3
  AND (claimed_by = $1 OR claimed_by LIKE $2)
ORDER BY lease_expires_at ASC, node_id ASC";

const SELECT_SUBMISSION_RECEIPT: &str = "
SELECT request_digest, result_json
FROM submission_receipts
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6";

const INSERT_SUBMISSION_RECEIPT: &str = "
INSERT INTO submission_receipts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, result_json
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO NOTHING";

const SAVE_CHECKPOINT_KEEP_LEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    initial_activity_deadline_at = CASE WHEN $1::text IS NOT NULL THEN NULL ELSE initial_activity_deadline_at END
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

const SAVE_CHECKPOINT_AND_RELEASE: &str = "
UPDATE nodes
SET draft_checkpoint = COALESCE($1, draft_checkpoint),
    status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL
WHERE node_id = $2 AND lease_epoch = $3 AND version = $4";

const UPDATE_SESSION_ON_CHECKPOINT: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    last_activity_at = GREATEST(last_activity_at, $1),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const CLOSE_SESSION_ON_CHECKPOINT_RELEASE: &str = "
UPDATE contribution_sessions
SET saved_checkpoint = 1,
    outcome = 'CHECKPOINT',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at),
    reported_input_tokens = reported_input_tokens + $2::bigint,
    reported_output_tokens = reported_output_tokens + $3::bigint,
    reported_total_tokens = reported_total_tokens + $4::bigint
WHERE node_id = $5 AND lease_epoch = $6 AND outcome = 'ACTIVE'";

const INSERT_NEGATIVE_CACHE: &str = "
INSERT INTO negative_cache(
    node_id, version, failure_class, strategy_fingerprint, tried_approach,
    lean_error_digest, verifiable_fact, recommended_action, member_key,
    model_family, compiler_fact, compiler_digest
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
RETURNING id";

const RELEASE_NODE_TO_OPEN: &str = "
UPDATE nodes
SET status = 'OPEN',
    claimed_by = NULL,
    lease_expires_at = NULL
WHERE node_id = $1 AND lease_epoch = $2 AND version = $3";

const CLOSE_SESSION_ON_FAILURE: &str = "
UPDATE contribution_sessions
SET outcome = 'FAILED',
    last_activity_at = GREATEST(last_activity_at, $1),
    ended_at = $1,
    active_seconds = GREATEST(0.0, GREATEST(last_activity_at, $1) - started_at)
WHERE node_id = $2 AND lease_epoch = $3 AND outcome = 'ACTIVE'";

const INSERT_TASK_NOTE: &str = "
INSERT INTO task_notes(
    task_id, node_id, author_member, author_role, kind, authority, content, created_at
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
RETURNING note_id";

const SELECT_TASK_NOTES: &str = "
SELECT note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at
FROM task_notes
WHERE task_id = $1
  AND ($2::text IS NULL OR node_id = $2)
  AND ($3::text IS NULL OR kind = $3)
  AND note_id > $4
ORDER BY note_id ASC
LIMIT $5";

const UPSERT_MEMBER_PRESENCE: &str = "
INSERT INTO member_presence(
    member_key, role, roles, harness, model_id, last_seen_at, last_action
) VALUES ($1, $2, $3, $4, $5, $6, $7)
ON CONFLICT(member_key) DO UPDATE SET
    role = EXCLUDED.role,
    roles = EXCLUDED.roles,
    harness = EXCLUDED.harness,
    model_id = EXCLUDED.model_id,
    last_seen_at = EXCLUDED.last_seen_at,
    last_action = EXCLUDED.last_action";

const LOCK_NODES_ASCENDING: &str = "
SELECT node_id, task_id, status, version, lease_epoch, claimed_by
FROM nodes
WHERE node_id = ANY($1)
ORDER BY node_id ASC
FOR UPDATE";
