//! Project-scoped member roster and idempotent `internal_score_events`
//! settlement sink (`DEC-07` Option A, `C-043`, `SEAM-05`).

use super::{conflict, forbidden, DbResult};
use pm_domain::projects::SettlementEvent;
use serde_json::{json, Value};
use sqlx::{PgConnection, Row};

const POINTS_EPSILON: f64 = 1e-9;

/// Return linked GitHub identities for all members (including owner) of
/// `project`, matched case-insensitively on `member_id` (`SEAM-05`).
pub(super) async fn roster(db: &mut PgConnection, project: &str) -> DbResult<Value> {
    let rows = sqlx::query(
        "SELECT g.member_id, g.github_id, g.login
         FROM pm_projects p
         JOIN github_members g
           ON LOWER(g.member_id) = LOWER(p.owner_id)
           OR LOWER(g.member_id) = ANY(SELECT LOWER(m) FROM unnest(p.members) m)
         WHERE p.project_id = $1
         ORDER BY g.github_id ASC",
    )
    .bind(project)
    .fetch_all(&mut *db)
    .await?;

    let mut members = Vec::with_capacity(rows.len());
    for row in rows {
        let member_id: String = row.try_get("member_id")?;
        let github_id: i64 = row.try_get("github_id")?;
        let login: String = row.try_get("login")?;
        members.push(json!({
            "member_id": member_id,
            "github_id": github_id,
            "login": login,
        }));
    }
    Ok(json!({
        "project_id": project,
        "members": members,
    }))
}

/// Idempotently append a `problem_pass` or `reversal` event into the append-only
/// `internal_score_events` ledger (migration `0012`).
///
/// For `reversal` events, binds exact `-orig_points` from the referenced
/// original row (after verifying `(orig_points + ev.points).abs() <= 1e-9`) so
/// migration `0012`'s exact `o.points = -$3` trigger never rejects IEEE-754
/// rounding drift. Replays with identical fields return `200 OK` with
/// `deduplicated: true`; mismatched replays return `409 Conflict`.
pub(super) async fn record(
    db: &mut PgConnection,
    project: &str,
    ev: &SettlementEvent,
) -> DbResult<Value> {
    // Enforce project scoping at the DB boundary: `ev.member_id` must match the
    // project's `owner_id` or `members` case-insensitively (same membership
    // predicate as `roster`). For reversals, `orig_member == ev.member_id`
    // below additionally prevents reversing a non-project member's score event.
    let member_in_project: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM pm_projects
             WHERE project_id = $1
               AND (LOWER(owner_id) = LOWER($2)
                    OR EXISTS (
                        SELECT 1 FROM unnest(members) AS m
                        WHERE LOWER(m) = LOWER($2)
                    ))
         )",
    )
    .bind(project)
    .bind(&ev.member_id)
    .fetch_one(&mut *db)
    .await?;
    if !member_in_project {
        return Err(forbidden("settlement_member_not_in_project"));
    }

    let effective_points = if ev.source == "reversal" {
        let Some(orig_id) = ev.reversal_of.as_deref() else {
            return Err(conflict("invalid_settlement_reversal"));
        };
        let orig: Option<(String, f64)> = sqlx::query_as(
            "SELECT member_id, points
             FROM internal_score_events
             WHERE event_id = $1 AND source <> 'reversal'",
        )
        .bind(orig_id)
        .fetch_optional(&mut *db)
        .await?;
        let Some((orig_member, orig_points)) = orig else {
            return Err(conflict("invalid_settlement_reversal"));
        };
        if orig_member != ev.member_id || (orig_points + ev.points).abs() > POINTS_EPSILON {
            return Err(conflict("invalid_settlement_reversal"));
        }
        -orig_points
    } else {
        ev.points
    };

    // Use targetless `ON CONFLICT DO NOTHING` so conflicts on ANY of migration
    // 0012's three unique constraints (`event_id` PK, `idempotency_key` UNIQUE,
    // and partial `internal_score_events_one_reversal (reversal_of)`) fall
    // through to the `idempotency_key` lookup below instead of aborting with
    // `23505` on `internal_score_events_pkey` during identical replays.
    let inserted = sqlx::query(
        "INSERT INTO internal_score_events
            (event_id, source, member_id, subject, points, ratio_snapshot,
             reversal_of, idempotency_key, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT DO NOTHING",
    )
    .bind(&ev.event_id)
    .bind(&ev.source)
    .bind(&ev.member_id)
    .bind(&ev.subject)
    .bind(effective_points)
    .bind(ev.ratio_snapshot)
    .bind(&ev.reversal_of)
    .bind(&ev.idempotency_key)
    .bind(ev.created_at)
    .execute(&mut *db)
    .await?;

    if inserted.rows_affected() == 1 {
        return Ok(json!({
            "event_id": ev.event_id,
            "idempotency_key": ev.idempotency_key,
            "deduplicated": false,
        }));
    }

    let existing = sqlx::query(
        "SELECT event_id, source, member_id, subject, points, ratio_snapshot, reversal_of
         FROM internal_score_events
         WHERE idempotency_key = $1",
    )
    .bind(&ev.idempotency_key)
    .fetch_optional(&mut *db)
    .await?;
    let Some(row) = existing else {
        return Err(conflict("settlement_idempotency_conflict"));
    };

    let stored_event_id: String = row.try_get("event_id")?;
    let stored_source: String = row.try_get("source")?;
    let stored_member: String = row.try_get("member_id")?;
    let stored_subject: String = row.try_get("subject")?;
    let stored_points: f64 = row.try_get("points")?;
    let stored_ratio: Option<f64> = row.try_get("ratio_snapshot")?;
    let stored_reversal_of: Option<String> = row.try_get("reversal_of")?;

    let ratio_matches = match (stored_ratio, ev.ratio_snapshot) {
        (None, None) => true,
        (Some(a), Some(b)) => (a - b).abs() <= POINTS_EPSILON,
        _ => false,
    };
    let identical = stored_event_id == ev.event_id
        && stored_source == ev.source
        && stored_member == ev.member_id
        && stored_subject == ev.subject
        && (stored_points - effective_points).abs() <= POINTS_EPSILON
        && ratio_matches
        && stored_reversal_of == ev.reversal_of;
    if !identical {
        return Err(conflict("settlement_idempotency_conflict"));
    }

    Ok(json!({
        "event_id": stored_event_id,
        "idempotency_key": ev.idempotency_key,
        "deduplicated": true,
    }))
}
