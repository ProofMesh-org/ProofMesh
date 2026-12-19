//! Ledger settlement, reversal, and correction-generation application for
//! Goldbach distribution verdicts.

use super::{
    parse_report_switch, report_enabled, ApplyOutcome, ReportOutcome, Roster, REPORT_SWITCH_KEY,
};
use crate::DataError;
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;

/// Append one `problem_pass` report settlement event under `key` and verify an
/// existing row is the identical replay, mirroring the manual confirm path's
/// ledger invariants.
async fn append_settle_event(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    member_id: &str,
    subject: &str,
    points: f64,
    now: f64,
) -> Result<(), DataError> {
    let inserted = sqlx::query(
        "INSERT INTO internal_score_events
            (event_id, source, member_id, subject, points, ratio_snapshot,
             reversal_of, idempotency_key, created_at)
         VALUES (gen_random_uuid()::text, 'problem_pass', $1, $2, $3, NULL, NULL, $4, $5)
         ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(member_id)
    .bind(subject)
    .bind(points)
    .bind(key)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(());
    }
    let stored: Option<(String, String, String, f64, Option<f64>)> = sqlx::query_as(
        "SELECT source, member_id, subject, points, ratio_snapshot
         FROM internal_score_events WHERE idempotency_key=$1",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((source, stored_member, stored_subject, stored_points, stored_ratio)) = stored else {
        return Err(DataError::Conflict(
            "score ledger settle key could not be verified".into(),
        ));
    };
    let identical = source == "problem_pass"
        && stored_member == member_id
        && stored_subject == subject
        && stored_points == points
        && stored_ratio.is_none();
    if !identical {
        return Err(DataError::Conflict(
            "score ledger idempotency conflict on report settle key".into(),
        ));
    }
    Ok(())
}

/// Next unused settle key generation for a corrected `posted` verdict after a
/// reversal. The first settlement keeps `{desk}:{submission}:settle:{member}`;
/// later generations append `:g2`, `:g3`, ... so the append-only ledger can
/// hold the corrected settlement without reusing the reversed original key.
async fn next_settle_key(
    tx: &mut Transaction<'_, Postgres>,
    base_key: &str,
) -> Result<String, DataError> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT idempotency_key FROM internal_score_events
         WHERE idempotency_key = $1 OR starts_with(idempotency_key, $1::text || ':g')",
    )
    .bind(base_key)
    .fetch_all(&mut **tx)
    .await?;
    let prefix = format!("{base_key}:g");
    let mut has_base = false;
    let mut max_generation: Option<u32> = None;
    for key in keys {
        if key == base_key {
            has_base = true;
        } else if let Some(generation) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.parse::<u32>().ok())
            .filter(|generation| *generation >= 2)
        {
            max_generation = Some(match max_generation {
                Some(current) => current.max(generation),
                None => generation,
            });
        }
    }
    if !has_base {
        return Ok(base_key.to_string());
    }
    let generation = max_generation
        .map(|generation| generation.saturating_add(1))
        .unwrap_or(2);
    Ok(format!("{base_key}:g{generation}"))
}

/// Append the single reversal of every unreversed `problem_pass` settlement
/// event of one report batch. Only exact report settle keys
/// (`{desk}:{submission_id}:settle:{member}` and their `:g{n}` correction
/// generations) are matched; `subject` is never used because a manual batch
/// `(desk=E, receipt_key=D:S)` shares the `D:S` subject with report batch
/// `(desk=D, submission_id=S)`. The ledger rows are located by key prefix, not
/// by the current roster or a stored UID mapping, so a legacy posted batch
/// whose member has since unbound can still be reversed. The schema trigger
/// re-checks that each reversal negates the original member and amount,
/// keeping append-only semantics intact.
async fn reverse_report_batch(
    tx: &mut Transaction<'_, Postgres>,
    desk: &str,
    submission_id: &str,
    now: f64,
) -> Result<usize, DataError> {
    let key_prefix = format!("{desk}:{submission_id}:settle:");
    let rows: Vec<(String, String, f64, String)> = sqlx::query_as(
        "SELECT o.event_id, o.member_id, o.points, o.idempotency_key
         FROM internal_score_events o
         WHERE o.source='problem_pass'
           AND starts_with(o.idempotency_key, $1::text)
           AND NOT EXISTS (
               SELECT 1 FROM internal_score_events r WHERE r.reversal_of=o.event_id
           )
         ORDER BY o.created_at, o.event_id",
    )
    .bind(&key_prefix)
    .fetch_all(&mut **tx)
    .await?;
    let reason = format!("receiver reversed report {desk}:{submission_id}");
    let mut reversed = 0usize;
    for (event_id, member_id, points, idempotency_key) in rows {
        // Report settlements are the exact `{desk}:{submission_id}:settle:{member}`
        // keys and their `:g{n}` correction generations. Never match by
        // `subject`: a manual batch `(desk=E, receipt_key=D:S)` shares the
        // subject `D:S` with report batch `(desk=D, submission_id=S)` while its
        // settle key is `E:D:S:settle:{member}`.
        let base_key = format!("{key_prefix}{member_id}");
        let generation_prefix = format!("{base_key}:g");
        let is_batch_settle = idempotency_key == base_key
            || idempotency_key
                .strip_prefix(&generation_prefix)
                .is_some_and(|generation| {
                    !generation.is_empty()
                        && generation.bytes().all(|b| b.is_ascii_digit())
                        && generation
                            .parse::<u32>()
                            .is_ok_and(|generation| generation >= 2)
                });
        if !is_batch_settle {
            continue;
        }
        let reversal_points = -points;
        let key = format!("reversal:{event_id}");
        let inserted = sqlx::query(
            "INSERT INTO internal_score_events
                (event_id, source, member_id, subject, points, ratio_snapshot,
                 reversal_of, idempotency_key, created_at)
             VALUES (gen_random_uuid()::text, 'reversal', $1, $2, $3, NULL, $4, $5, $6)
             ON CONFLICT DO NOTHING",
        )
        .bind(&member_id)
        .bind(&reason)
        .bind(reversal_points)
        .bind(&event_id)
        .bind(&key)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        if inserted.rows_affected() == 1 {
            reversed += 1;
            continue;
        }
        // ON CONFLICT DO NOTHING is only acceptable when the original event
        // already has a matching reversal (idempotent replay).
        let existing: Option<(String, f64)> = sqlx::query_as(
            "SELECT member_id, points FROM internal_score_events WHERE reversal_of=$1",
        )
        .bind(&event_id)
        .fetch_optional(&mut **tx)
        .await?;
        let matches = existing.is_some_and(|(stored_member, stored_points)| {
            stored_member == member_id && stored_points == reversal_points
        });
        if !matches {
            return Err(DataError::Conflict(
                "score ledger reversal conflict for reversed report batch".into(),
            ));
        }
    }
    Ok(reversed)
}

/// Apply one distributions verdict: `posted` appends one `problem_pass`
/// event per known award UID under the shared settle key
/// (`{submission_id}:settle:{member_id}`, idempotent against the manual
/// confirm path) and drains the staged pass; `reversed` appends one reversal
/// per booked settlement event of the batch and drains it (a later corrected
/// `posted` settles under a new settle-key generation); `no_credit` drains
/// with zero events; `pending` changes nothing. Requires both the report
/// switch and the ledger switch: with the ledger off the whole apply is a
/// no-op ([`ApplyOutcome::NotApplied`]), so a batch is never resolved without
/// its awards being recorded.
#[allow(clippy::too_many_arguments)]
pub async fn apply_report_result(
    pool: &crate::PgPoolHandle,
    desk: &str,
    submission_id: &str,
    outcome: &ReportOutcome,
    roster: &Roster,
    now: f64,
) -> Result<ApplyOutcome, DataError> {
    if desk.is_empty() || desk.contains(':') {
        return Err(DataError::Query("invalid batch desk".into()));
    }
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid report time".into()));
    }
    if matches!(outcome, ReportOutcome::Pending) {
        return Ok(ApplyOutcome::NotApplied);
    }
    if !report_enabled(pool).await? || !ledger_enabled(pool).await? {
        return Ok(ApplyOutcome::NotApplied);
    }
    // One transaction for validation, ledger append and staging drain, under
    // the same `(schema, desk, submission_id)` receipt advisory lock as
    // confirm_problem_pass: the manual and report paths serialize on the
    // batch identity and cannot mix (A5).
    let mut tx = pool.begin_read_write().await?;
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext(current_schema() || chr(31) || $1), hashtext($2))",
    )
    .bind(desk)
    .bind(submission_id)
    .execute(&mut *tx)
    .await?;
    let report_switch: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(REPORT_SWITCH_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let ledger_switch: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(crate::score_ledger::SWITCH_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    if !report_switch
        .as_deref()
        .map(parse_report_switch)
        .unwrap_or(false)
        || !ledger_switch
            .as_deref()
            .map(crate::score_ledger::parse_score_ledger_switch)
            .unwrap_or(false)
    {
        return Ok(ApplyOutcome::NotApplied);
    }
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE")
            .bind(crate::problem_pass::STAGING_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((raw, version)) = row else {
        return Err(DataError::NotFound(format!(
            "staged problem pass {submission_id:?} not found"
        )));
    };
    let value: Value = serde_json::from_str(&raw).map_err(|err| {
        DataError::Decode(format!("problem-pass staging row is not valid json: {err}"))
    })?;
    let mut doc = crate::problem_pass::ProblemPassStaging::read(&value).ok_or_else(|| {
        DataError::Decode("problem-pass staging row has an unsupported shape".into())
    })?;
    let Some(index) = doc
        .items
        .iter()
        .position(|item| item.receipt_key == submission_id && item.desk.as_deref() == Some(desk))
    else {
        return Err(DataError::NotFound(format!(
            "staged problem pass {submission_id:?} not found"
        )));
    };
    let mut frozen_members: std::collections::BTreeSet<String> =
        doc.items[index].ratio_vector.keys().cloned().collect();
    if frozen_members.is_empty() {
        // Cold-start: the staged item has no ratio vector yet, so the frozen
        // member set is the currently-bound roster; a later binding joins via
        // the next amendment instead of walling this batch.
        frozen_members = roster.keys().cloned().collect();
    }
    // Prefer the UIDs actually present in the frozen first-send body so a
    // member that bound after the send (or unbound) cannot wall the first
    // settlement; fall back to the frozen-member/roster intersection.
    let sent_uids: Option<std::collections::BTreeSet<u64>> = doc.items[index]
        .frozen_request_body
        .as_deref()
        .and_then(|body| {
            serde_json::from_str::<Value>(body).ok().and_then(|v| {
                v.get("members").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(|m| m.get("uid").and_then(Value::as_u64))
                        .collect::<std::collections::BTreeSet<u64>>()
                })
            })
        });
    // Frozen UID mappings take precedence over the live roster so a member
    // unbound or renamed after the first send keeps its attribution.
    let mut uid_to_member: BTreeMap<u64, String> = doc.items[index]
        .frozen_uid_members
        .iter()
        .flatten()
        .filter(|(_, member)| !member.trim().is_empty())
        .map(|(uid, member)| (*uid, member.clone()))
        .collect();
    for (member, (uid, _)) in roster {
        uid_to_member.entry(*uid).or_insert_with(|| member.clone());
    }
    let already_confirmed = doc.items[index].confirmed;
    let previously_confirmed_points = doc.items[index].confirmed_points;
    let previously_verdict = doc.items[index].confirmed_verdict.clone();
    let previously_awards = doc.items[index].confirmed_awards.clone();
    let subject = format!("{desk}:{submission_id}");
    let settle_key = |member: &str| format!("{desk}:{submission_id}:settle:{member}");
    let mut awarded_points = 0f64;
    if matches!(outcome, ReportOutcome::Reversed) {
        if already_confirmed && matches!(previously_verdict.as_deref(), Some("no_credit")) {
            return Err(DataError::Conflict(
                "a no_credit batch cannot be replayed as reversed".into(),
            ));
        }
        let reversed = reverse_report_batch(&mut tx, desk, submission_id, now).await?;
        if already_confirmed && previously_verdict.as_deref() == Some("reversed") && reversed == 0 {
            // Idempotent replay: the batch was already reversed and the
            // ledger holds exactly one reversal per settled event.
            tx.commit().await?;
            return Ok(ApplyOutcome::Applied);
        }
        doc.items[index].confirmed = true;
        doc.items[index].confirmed_verdict = Some("reversed".to_owned());
        if !already_confirmed {
            doc.items[index].confirmed_points = 0.;
            doc.items[index].confirmed_awards = Some(Vec::new());
        }
        // For an already-settled batch, keep the last posted settlement's
        // amount and per-UID awards in staging as history; the ledger rows
        // and their reversals are authoritative for the net balance (zero
        // after a full reversal). A later corrected `posted` verdict replaces
        // these fields with the corrected settlement.
        let payload = serde_json::to_string(&doc)
            .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
        let updated = sqlx::query(
            "UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3",
        )
        .bind(crate::problem_pass::STAGING_KEY)
        .bind(&payload)
        .bind(version)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(DataError::Conflict(
                "problem-pass staging write conflict".into(),
            ));
        }
        tx.commit().await?;
        return Ok(ApplyOutcome::Applied);
    }
    if let ReportOutcome::Posted { awards } = outcome {
        let mut seen = std::collections::BTreeSet::new();
        for (uid, units) in awards {
            if !seen.insert(*uid) {
                return Err(DataError::Decode("duplicate award uid".into()));
            }
            awarded_points += *units as f64;
        }
        // Only a new settlement needs every requested UID mapped to a stable
        // member; reversal locates the already-booked ledger rows directly.
        let expected: BTreeMap<u64, String> = match &sent_uids {
            Some(uids) if !uids.is_empty() => uids
                .iter()
                .map(|uid| {
                    let member = uid_to_member.get(uid).cloned().ok_or_else(|| {
                        DataError::Conflict(format!(
                            "frozen report UID {uid} has no stable member mapping"
                        ))
                    })?;
                    Ok((*uid, member))
                })
                .collect::<Result<BTreeMap<_, _>, DataError>>()?,
            _ => roster
                .iter()
                .filter(|(member, _)| frozen_members.contains(*member))
                .map(|(member, (uid, _))| (*uid, member.clone()))
                .collect(),
        };
        let resettle_after_reversal =
            already_confirmed && matches!(previously_verdict.as_deref(), Some("reversed"));
        if already_confirmed && !resettle_after_reversal {
            if matches!(previously_verdict.as_deref(), Some("no_credit")) {
                return Err(DataError::Conflict(
                    "a no_credit batch cannot be replayed as posted".into(),
                ));
            }
            if (awarded_points - previously_confirmed_points).abs() > 1e-9 {
                return Err(DataError::Conflict(
                    "confirmed report batch replayed with different awards".into(),
                ));
            }
            // The batch identity is `(desk, submission_id)`; compare against
            // the per-UID awards recorded at settlement time so a later roster
            // binding cannot make an identical replay look different.
            if let Some(stored) = &previously_awards {
                let stored_map: BTreeMap<u64, f64> = stored.iter().cloned().collect();
                let incoming: BTreeMap<u64, f64> = awards
                    .iter()
                    .map(|(uid, units)| (*uid, *units as f64))
                    .collect();
                if stored_map.len() != incoming.len() || stored_map != incoming {
                    return Err(DataError::Conflict(
                        "confirmed report batch replayed with different per-member awards".into(),
                    ));
                }
            } else {
                // Legacy staging documents carry no confirmed_awards: compare
                // against the recorded ledger rows (including the desk subject).
                let stored_uids: std::collections::BTreeSet<u64> =
                    expected.keys().copied().collect();
                if !seen.is_subset(&stored_uids) || seen.len() != stored_uids.len() {
                    return Err(DataError::Conflict(
                        "confirmed report batch replayed with a different member set".into(),
                    ));
                }
                for (uid, units) in awards {
                    let Some(member_id) = expected.get(uid) else {
                        return Err(DataError::Conflict(
                            "confirmed batch is missing a recorded member award".into(),
                        ));
                    };
                    let key = settle_key(member_id);
                    let stored: Option<(String, String, f64)> = sqlx::query_as(
                        "SELECT source, subject, points FROM internal_score_events
                         WHERE idempotency_key=$1",
                    )
                    .bind(&key)
                    .fetch_optional(&mut *tx)
                    .await?;
                    let Some((source, stored_subject, stored_points)) = stored else {
                        return Err(DataError::Conflict(
                            "confirmed batch is missing a recorded member award".into(),
                        ));
                    };
                    if source != "problem_pass"
                        || stored_subject != subject
                        || (stored_points - *units as f64).abs() > 1e-9
                    {
                        return Err(DataError::Conflict(
                            "confirmed report batch replayed with different per-member awards"
                                .into(),
                        ));
                    }
                }
            }
            tx.commit().await?;
            return Ok(ApplyOutcome::Applied);
        }
        if resettle_after_reversal {
            // Defensive: a batch recorded as reversed must have a zero net
            // ledger baseline before the corrected settlement is booked
            // (also repairs a legacy row where only the staging flag moved).
            reverse_report_batch(&mut tx, desk, submission_id, now).await?;
        }
        // Validate the complete UID set against the frozen members that are
        // currently bound to a GitHub UID. First settlement uses the frozen
        // expectation; a corrected posted after `reversed` keeps the UID set
        // of the reversed posted receipt when it is recorded.
        let required_uids: std::collections::BTreeSet<u64> = if resettle_after_reversal {
            match &previously_awards {
                Some(stored) if !stored.is_empty() => stored.iter().map(|(uid, _)| *uid).collect(),
                _ => expected.keys().copied().collect(),
            }
        } else {
            expected.keys().copied().collect()
        };
        for (uid, _) in awards {
            if !required_uids.contains(uid) {
                return Err(DataError::Query(
                    "distribution response names a UID that was not requested".into(),
                ));
            }
        }
        if seen.len() != required_uids.len() {
            return Err(DataError::Query(
                "distribution response omits a requested member UID".into(),
            ));
        }
        for (uid, units) in awards {
            let Some(member_id) = expected.get(uid) else {
                return Err(DataError::Query(
                    "distribution response names a UID that was not requested".into(),
                ));
            };
            let points = *units as f64;
            if !points.is_finite() || points < 0. {
                return Err(DataError::Query("invalid report award".into()));
            }
            let base_key = settle_key(member_id);
            let key = if resettle_after_reversal {
                next_settle_key(&mut tx, &base_key).await?
            } else {
                base_key
            };
            append_settle_event(&mut tx, &key, member_id, &subject, points, now).await?;
        }
    } else if matches!(outcome, ReportOutcome::NoCredit) && already_confirmed {
        if matches!(previously_verdict.as_deref(), Some("posted")) {
            return Err(DataError::Conflict(
                "a posted batch cannot be replayed as no_credit".into(),
            ));
        }
        if previously_confirmed_points.abs() > 1e-9 {
            return Err(DataError::Conflict(
                "a credited batch cannot be replayed as no_credit".into(),
            ));
        }
        if let Some(stored) = &previously_awards {
            if !stored.is_empty() {
                return Err(DataError::Conflict(
                    "a batch with recorded awards cannot be replayed as no_credit".into(),
                ));
            }
        }
        // Legacy documents carry neither confirmed_verdict nor confirmed_awards:
        // verify no ledger rows exist for ANY frozen member (not only those
        // that happen to be bound in the current roster).
        for member_id in &frozen_members {
            let key = settle_key(member_id);
            let exists: Option<i32> =
                sqlx::query_scalar("SELECT 1 FROM internal_score_events WHERE idempotency_key=$1")
                    .bind(&key)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_some() {
                return Err(DataError::Conflict(
                    "a batch with recorded awards cannot be replayed as no_credit".into(),
                ));
            }
        }
        tx.commit().await?;
        return Ok(ApplyOutcome::Applied);
    }
    doc.items[index].confirmed = true;
    doc.items[index].confirmed_points = awarded_points;
    doc.items[index].confirmed_verdict = Some(match outcome {
        ReportOutcome::Posted { .. } => "posted".to_owned(),
        ReportOutcome::Reversed => "reversed".to_owned(),
        _ => "no_credit".to_owned(),
    });
    doc.items[index].confirmed_awards = Some(match outcome {
        ReportOutcome::Posted { awards } => awards
            .iter()
            .map(|(uid, units)| (*uid, *units as f64))
            .collect(),
        _ => Vec::new(),
    });
    let payload = serde_json::to_string(&doc)
        .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
    let updated = sqlx::query(
        "UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3",
    )
    .bind(crate::problem_pass::STAGING_KEY)
    .bind(&payload)
    .bind(version)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(DataError::Conflict(
            "problem-pass staging write conflict".into(),
        ));
    }
    tx.commit().await?;
    Ok(ApplyOutcome::Applied)
}

async fn ledger_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(crate::score_ledger::SWITCH_KEY)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row
        .as_deref()
        .map(crate::score_ledger::parse_score_ledger_switch)
        .unwrap_or(false))
}
