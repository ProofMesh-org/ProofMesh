//! Lease claiming, renewal, checkpointing, failure reporting, notes, presence,
//! and ascending-order row-lock helpers (`pm-data::repo::nodes::claim`).

mod handoff;
mod lease;
mod next;
mod notes;
mod sql;
mod targeted;
#[cfg(test)]
mod tests;

pub(super) use handoff::{record_or_replay_submission_receipt, report_failure, save_checkpoint};
pub(super) use lease::{get_lease_status, list_active_leases, list_open_nodes, renew_lease};
pub(super) use next::claim_next_node;
pub(super) use notes::{list_notes, lock_nodes_ascending, post_note, report_presence};
pub(super) use targeted::{check_dispatch, claim_node, lock_target, start_lease};

use super::decode_json_vec;
use crate::DataError;
use sql::COUNT_UNSATISFIED_DEPS;
use sqlx::postgres::PgRow;

pub(super) struct LockedTarget {
    pub node: PgRow,
    pub checked_at: f64,
    task: PgRow,
}

fn retry_after_seconds(retry_at: f64, now: f64) -> Option<u64> {
    (retry_at > now).then_some((retry_at - now).ceil() as u64)
}

pub(super) fn initial_claim_expiries(
    now: f64,
    capped_lease_expiry: f64,
    initial_activity_ttl_seconds: f64,
    planner_override: bool,
) -> (f64, Option<f64>) {
    if planner_override || initial_activity_ttl_seconds <= 0.0 {
        return (capped_lease_expiry, None);
    }
    let init_deadline = (now + initial_activity_ttl_seconds).min(capped_lease_expiry);
    (init_deadline, Some(init_deadline))
}

pub(super) const DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS: f64 = 1800.0;

pub(super) fn effective_checkpoint_lease_ttl(lease_ttl_seconds: Option<f64>) -> f64 {
    lease_ttl_seconds
        .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
        .unwrap_or(DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS)
}

// Validate at the post-lock primary time, but charge pool and lock waits
// against the requested TTL. Simulated fixtures advance by the same interval.
async fn extension_times(
    db: &mut sqlx::PgConnection,
    caller_now: f64,
    started: std::time::Instant,
) -> Result<(f64, f64), DataError> {
    let elapsed = started.elapsed().as_secs_f64();
    let checked_at = super::member_quota::lease_now(db, caller_now + elapsed).await?;
    Ok((checked_at - elapsed, checked_at))
}

pub(super) fn compute_renew_expiry(
    now: f64,
    lease_ttl_seconds: f64,
    old_expiry: Option<f64>,
    initial_deadline: Option<f64>,
    planner_override: bool,
    capped_expiry_value: f64,
    session_deadline: Option<f64>,
) -> f64 {
    let mut next_expiry = if planner_override {
        old_expiry.map_or(now + lease_ttl_seconds, |old| {
            old.max(now + lease_ttl_seconds)
        })
    } else {
        capped_expiry_value
    };
    if !planner_override {
        if let Some(init_dl) = initial_deadline {
            // Do not extend past the initial-activity window before first
            // substantive activity, and never shrink a pre-existing lease whose
            // expiry was already beyond `init_dl`.
            let cap = old_expiry.map_or(init_dl, |old| init_dl.max(old));
            next_expiry = next_expiry.min(cap);
        }
    }
    if let Some(deadline) = session_deadline {
        next_expiry = next_expiry.min(deadline);
    }
    next_expiry
}

pub(super) fn compute_checkpoint_keep_lease_expiry(
    now: f64,
    old_expiry: Option<f64>,
    initial_deadline_after: Option<f64>,
    capped_proposed_expiry: f64,
    session_deadline: Option<f64>,
) -> f64 {
    let mut next_expiry = old_expiry.unwrap_or(now).max(capped_proposed_expiry);
    if let Some(init_dl) = initial_deadline_after {
        // Blank checkpoints do not clear the initial-activity window and must
        // not bypass it, while never shrinking an already longer lease.
        let cap = old_expiry.map_or(init_dl, |old| init_dl.max(old));
        next_expiry = next_expiry.min(cap);
    }
    if let Some(deadline) = session_deadline {
        next_expiry = next_expiry.min(deadline);
    }
    next_expiry
}

pub(super) fn task_permits_claim(
    status: &str,
    dispatch_enabled: i32,
    planner_override: bool,
) -> bool {
    status == "ACTIVE" && (planner_override || dispatch_enabled != 0)
}

pub(super) async fn dependencies_ready(
    db: &mut sqlx::PgConnection,
    depends_on: &[String],
) -> Result<bool, DataError> {
    if depends_on.is_empty() {
        return Ok(true);
    }
    let unsatisfied: i64 = sqlx::query_scalar(COUNT_UNSATISFIED_DEPS)
        .bind(depends_on)
        .fetch_one(db)
        .await?;
    Ok(unsatisfied == 0)
}

pub(super) fn task_matches_claim_policy(
    task_status: &str,
    dispatch_enabled: i32,
    tags_raw: &str,
    required_tags: &[String],
) -> Result<bool, DataError> {
    if !task_permits_claim(task_status, dispatch_enabled, false) {
        return Ok(false);
    }
    if required_tags.is_empty() {
        return Ok(true);
    }
    let tags = decode_json_vec(tags_raw)?;
    Ok(required_tags
        .iter()
        .all(|required| tags.iter().any(|tag| tag == required)))
}
