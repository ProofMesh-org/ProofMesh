//! #507 S2 v1: problem-pass hook and staging, ledger confirmation split.
//!
//! The main site accepts a collective submission out-of-band; the moment our
//! side observes `REMOTE_ACCEPTED` (the `goldbach_outbox` runtime document)
//! the pass is *captured* into a staging snapshot together with the cluster
//! ratio vector at that instant — the split weights are time-sensitive and
//! must be frozen at capture, not at confirmation. The ledger itself stays
//! untouched until the counterparty's confirmed score arrives
//! (`confirm_problem_pass`), which expands `total × ratio` into one
//! `problem_pass` event per cluster member and drains the staged item.
//!
//! Design contract (user decision 2026-12-15, slice plan (b)): the ledger
//! holds confirmed scores only — no placeholder rows ever. Capture is gated
//! by its own switch (`problem_pass_hook_enabled`, default off); confirmation
//! writes go through [`crate::score_ledger::ScoreLedgerRepository`] and are
//! gated by the existing `internal_score_ledger` switch.
//!
//! Ratio source for v1 is the ledger balance share (pm-data local). An empty
//! vector means "nothing splittable": confirm then appends zero events and
//! records the drain without inventing numbers. The counterparty's
//! submission-interface contract (S2 v2) may replace this source.

use crate::DataError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const STAGING_KEY: &str = "problem_pass_staging";
pub const HOOK_SWITCH_KEY: &str = "problem_pass_hook_enabled";
const STAGING_SCHEMA_VERSION: u64 = 1;
const OUTBOX_KEY: &str = "goldbach_outbox";
const ACCEPTED_STATE: &str = "REMOTE_ACCEPTED";
/// `(source, member_id, subject, points, ratio_snapshot)` read back to verify a
/// conflicting settle key inside the settlement transaction.
type SettleRow = (String, String, String, f64, Option<f64>);

/// One captured pass: the split weights frozen at capture instant.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StagedProblemPass {
    /// Idempotency anchor (outbox entry idempotency key or map key).
    pub receipt_key: String,
    pub task_id: String,
    /// member -> share of the cluster at capture instant.
    pub ratio_vector: BTreeMap<String, f64>,
    pub captured_at: f64,
    /// True once a confirmed score has been drained into the ledger.
    pub confirmed: bool,
    /// Points actually appended at confirmation (0 when unsplitable).
    pub confirmed_points: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProblemPassStaging {
    pub schema_version: u64,
    pub captured_at: f64,
    pub items: Vec<StagedProblemPass>,
}

impl ProblemPassStaging {
    pub fn empty() -> Self {
        Self {
            schema_version: STAGING_SCHEMA_VERSION,
            captured_at: 0.,
            items: Vec::new(),
        }
    }

    pub fn read(value: &Value) -> Option<Self> {
        // A complete document with an unknown schema version must not be
        // silently read as v1 (review C4).
        if value.get("schema_version").and_then(Value::as_u64) != Some(STAGING_SCHEMA_VERSION) {
            return None;
        }
        serde_json::from_value(value.clone()).ok()
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).ok().unwrap_or(Value::Null)
    }

    pub fn known_keys(&self) -> std::collections::BTreeSet<String> {
        self.items
            .iter()
            .map(|item| item.receipt_key.clone())
            .collect()
    }
}

/// Parse the capture switch document; anything missing or malformed stays off.
pub fn parse_problem_pass_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub async fn problem_pass_hook_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(HOOK_SWITCH_KEY)
            .fetch_optional(pool.pool())
            .await?;
    Ok(row
        .as_deref()
        .map(parse_problem_pass_switch)
        .unwrap_or(false))
}

/// Cluster share of each member's ledger balance; empty when the ledger
/// holds nothing (nothing splittable — documented, never invented).
pub fn ratio_vector(balances: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    // Only finite positive balances contribute to both numerator and
    // denominator; a negative balance must never inflate a positive member's
    // share above 100% (review C3).
    let positive: Vec<(&String, f64)> = balances
        .iter()
        .filter(|(_, points)| points.is_finite() && **points > 0.)
        .map(|(member, points)| (member, *points))
        .collect();
    let total: f64 = positive.iter().map(|(_, points)| *points).sum();
    if !total.is_finite() || total <= 0. {
        return BTreeMap::new();
    }
    positive
        .into_iter()
        .map(|(member, points)| (member.clone(), points / total))
        .collect()
}

/// Diff accepted receipts against already-staged keys; newly accepted ones
/// become staged items carrying the frozen ratio vector.
pub fn stage_new_passes(
    previous: &ProblemPassStaging,
    accepted: &[(String, String)],
    ratios: &BTreeMap<String, f64>,
    now: f64,
) -> Vec<StagedProblemPass> {
    let known = previous.known_keys();
    accepted
        .iter()
        .filter(|(key, _)| !known.contains(key))
        .map(|(key, task_id)| StagedProblemPass {
            receipt_key: key.clone(),
            task_id: task_id.clone(),
            ratio_vector: ratio_vector(ratios),
            captured_at: now,
            confirmed: false,
            confirmed_points: 0.,
        })
        .collect()
}

/// Expand a confirmed total over the frozen ratio vector: one
/// (member, points, ratio) triple per positive-share member.
pub fn expand_confirmation(item: &StagedProblemPass, total_points: f64) -> Vec<(String, f64, f64)> {
    if !total_points.is_finite() || total_points <= 0. {
        return Vec::new();
    }
    item.ratio_vector
        .iter()
        .map(|(member, ratio)| (member.clone(), total_points * ratio, *ratio))
        .collect()
}

/// Staging document paired with the `runtime_settings.version` it was read
/// at. Writers save back through [`save_staging_cas`] so a concurrent writer
/// can never be silently overwritten (lost-update guard).
#[derive(Debug, Clone)]
pub struct StagedSnapshot {
    pub doc: ProblemPassStaging,
    pub version: i64,
}

pub async fn load_staging_snapshot(
    pool: &crate::PgPoolHandle,
) -> Result<StagedSnapshot, DataError> {
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1")
            .bind(STAGING_KEY)
            .fetch_optional(pool.pool())
            .await?;
    Ok(match row {
        Some((raw, version)) => {
            // A row that exists but will not parse is corruption, not absence:
            // returning an empty document here would let the next capture CAS
            // over every unresolved/confirmed item (review C4). Fail loudly
            // and leave the bytes untouched instead.
            let doc = serde_json::from_str::<Value>(&raw)
                .map_err(|err| {
                    DataError::Decode(format!("problem-pass staging row is not valid json: {err}"))
                })
                .and_then(|doc| {
                    ProblemPassStaging::read(&doc).ok_or_else(|| {
                        DataError::Decode(
                            "problem-pass staging row has an unsupported shape".into(),
                        )
                    })
                })?;
            StagedSnapshot { doc, version }
        }
        // Version 0 marks "row absent"; the CAS insert creates it at 1.
        None => StagedSnapshot {
            doc: ProblemPassStaging::empty(),
            version: 0,
        },
    })
}

pub async fn load_staging(pool: &crate::PgPoolHandle) -> Result<ProblemPassStaging, DataError> {
    Ok(load_staging_snapshot(pool).await?.doc)
}

/// Compare-and-swap write against the staging row's `version` column:
/// applies only when the row still carries `expected_version` (0 = row
/// absent, inserted at version 1). Returns `false` when a concurrent writer
/// moved the version first; callers reload and retry instead of losing the
/// update.
pub async fn save_staging_cas(
    pool: &crate::PgPoolHandle,
    staging: &ProblemPassStaging,
    expected_version: i64,
) -> Result<bool, DataError> {
    let payload = serde_json::to_string(staging)
        .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
    let applied = if expected_version <= 0 {
        let res = sqlx::query(
            "INSERT INTO runtime_settings(name, value, version) VALUES($1, $2, 1)
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(STAGING_KEY)
        .bind(&payload)
        .execute(pool.pool())
        .await?;
        res.rows_affected() == 1
    } else {
        let res = sqlx::query(
            "UPDATE runtime_settings SET value = $2, version = version + 1
             WHERE name = $1 AND version = $3",
        )
        .bind(STAGING_KEY)
        .bind(&payload)
        .bind(expected_version)
        .execute(pool.pool())
        .await?;
        res.rows_affected() == 1
    };
    Ok(applied)
}

async fn ledger_balances(
    pool: &crate::PgPoolHandle,
    now: f64,
) -> Result<BTreeMap<String, f64>, DataError> {
    let rows: Vec<(String, f64)> = sqlx::query_as(
        "SELECT member_id, SUM(points) FROM internal_score_events
          WHERE created_at <= $1
          GROUP BY member_id",
    )
    .bind(now)
    .fetch_all(pool.pool())
    .await?;
    Ok(rows.into_iter().collect())
}

/// One capture pass: read the outbox document, diff `REMOTE_ACCEPTED`
/// entries against staging, freeze the current ratio vector into the new
/// items, persist. Read-only against business tables; the only write is the
/// staging snapshot row. Returns the newly staged items.
pub async fn capture_problem_passes(
    pool: &crate::PgPoolHandle,
    now: f64,
) -> Result<Vec<StagedProblemPass>, DataError> {
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid problem-pass time".into()));
    }
    if !problem_pass_hook_enabled(pool).await? {
        return Ok(Vec::new());
    }
    let outbox_doc: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(OUTBOX_KEY)
            .fetch_optional(pool.pool())
            .await?;
    let outbox: Value = match outbox_doc.as_deref() {
        None => Value::Null,
        Some(raw) => serde_json::from_str::<Value>(raw)
            .map_err(|_| DataError::Query("invalid goldbach outbox document".into()))?,
    };
    let mut accepted: Vec<(String, String)> = Vec::new();
    if let Some(entries) = outbox["entries"].as_object() {
        for (key, entry) in entries {
            // Only the official ACCEPTED verdict freezes a pass; upload
            // registration (`REMOTE_ACCEPTED`) alone never does (review C1).
            if entry["state"].as_str() != Some(ACCEPTED_STATE)
                || entry["remote_status"].as_str() != Some("accepted")
            {
                continue;
            }
            let receipt_key = entry["accepted"]["submission_id"]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    entry["idempotency_key"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| key.clone());
            let task_id = entry["task_id"].as_str().unwrap_or_default().to_string();
            accepted.push((receipt_key, task_id));
        }
    }
    let balances = ledger_balances(pool, now).await?;
    let mut snapshot = load_staging_snapshot(pool).await?;
    let mut new_items = stage_new_passes(&snapshot.doc, &accepted, &balances, now);
    if new_items.is_empty() {
        return Ok(Vec::new());
    }
    let mut doc = ProblemPassStaging {
        schema_version: STAGING_SCHEMA_VERSION,
        captured_at: now,
        items: snapshot.doc.items.clone(),
    };
    doc.items.extend(new_items.clone());
    for _ in 0..3 {
        if save_staging_cas(pool, &doc, snapshot.version).await? {
            return Ok(new_items);
        }
        // A concurrent writer moved the version: reload, re-derive what is
        // still missing (stage_new_passes skips already-staged receipts) and
        // retry the CAS instead of losing either update.
        snapshot = load_staging_snapshot(pool).await?;
        new_items = stage_new_passes(&snapshot.doc, &accepted, &balances, now);
        if new_items.is_empty() {
            // A concurrent writer already staged every accepted receipt: no
            // write is needed (avoids bumping the version for nothing).
            return Ok(Vec::new());
        }
        doc.items = snapshot.doc.items.clone();
        doc.items.extend(new_items.clone());
        doc.captured_at = now;
    }
    Err(DataError::Query(
        "problem-pass staging write conflict".into(),
    ))
}

/// Confirmation drain: append `problem_pass` ledger events (total × frozen
/// ratio, one per cluster member) through the switch-gated ledger repository,
/// then mark the staged item drained. Idempotent: a confirmed item is never
/// split twice, and the ledger's idempotency keys guard replays. Returns the
/// number of ledger events appended for this receipt.
pub async fn confirm_problem_pass(
    repo: &crate::repo::PgRepositories,
    receipt_key: &str,
    total_points: f64,
    now: f64,
) -> Result<usize, DataError> {
    if !total_points.is_finite() || total_points < 0. {
        return Err(DataError::Query("invalid confirmed points".into()));
    }
    if !now.is_finite() || now < 0. {
        return Err(DataError::Query("invalid problem-pass time".into()));
    }
    let mut tx = repo.pool.begin_read_write().await?;
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;
    // Serialize all settlement writers of this receipt.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()), hashtext($1))")
        .bind(receipt_key)
        .execute(&mut *tx)
        .await?;
    let switch: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(crate::score_ledger::SWITCH_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    if !switch
        .as_deref()
        .map(crate::score_ledger::parse_score_ledger_switch)
        .unwrap_or(false)
    {
        // Ledger off: leave the staged item retryable (review C2).
        return Ok(0usize);
    }
    let row: Option<(String, i64)> =
        sqlx::query_as("SELECT value, version FROM runtime_settings WHERE name=$1 FOR UPDATE")
            .bind(STAGING_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((raw, version)) = row else {
        return Err(DataError::NotFound(format!(
            "staged problem pass {receipt_key:?} not found"
        )));
    };
    let value: Value = serde_json::from_str(&raw).map_err(|err| {
        DataError::Decode(format!("problem-pass staging row is not valid json: {err}"))
    })?;
    let mut doc = ProblemPassStaging::read(&value).ok_or_else(|| {
        DataError::Decode("problem-pass staging row has an unsupported shape".into())
    })?;
    let Some(index) = doc
        .items
        .iter()
        .position(|item| item.receipt_key == receipt_key)
    else {
        return Err(DataError::NotFound(format!(
            "staged problem pass {receipt_key:?} not found"
        )));
    };
    if doc.items[index].confirmed {
        return Ok(0usize);
    }
    let splits = expand_confirmation(&doc.items[index], total_points);
    let mut appended = 0usize;
    for (member_id, points, ratio) in &splits {
        if !points.is_finite() || *points < 0. || !ratio.is_finite() || !(0. ..=1.).contains(ratio)
        {
            return Err(DataError::Query("invalid problem-pass split".into()));
        }
        let key = format!("{receipt_key}:settle:{member_id}");
        let inserted = sqlx::query(
            "INSERT INTO internal_score_events
                (event_id, source, member_id, subject, points, ratio_snapshot,
                 reversal_of, idempotency_key, created_at)
             VALUES (gen_random_uuid()::text, 'problem_pass', $1, $2, $3, $4, NULL, $5, $6)
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(member_id)
        .bind(receipt_key)
        .bind(*points)
        .bind(*ratio)
        .bind(&key)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 1 {
            appended += 1;
        } else {
            let stored: Option<SettleRow> = sqlx::query_as(
                "SELECT source, member_id, subject, points, ratio_snapshot
                 FROM internal_score_events WHERE idempotency_key=$1",
            )
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((source, stored_member, stored_subject, stored_points, stored_ratio)) = stored
            else {
                return Err(DataError::Conflict(
                    "score ledger settle key could not be verified".into(),
                ));
            };
            let identical = source == "problem_pass"
                && stored_member == *member_id
                && stored_subject == receipt_key
                && stored_points == *points
                && stored_ratio == Some(*ratio);
            if !identical {
                return Err(DataError::Conflict(
                    "score ledger idempotency conflict on problem-pass settle key".into(),
                ));
            }
        }
    }
    let total_appended: f64 = splits.iter().map(|(_, points, _)| *points).sum();
    doc.items[index].confirmed = true;
    doc.items[index].confirmed_points = total_appended;
    let payload = serde_json::to_string(&doc)
        .map_err(|_| DataError::Decode("invalid problem-pass staging".into()))?;
    let updated = sqlx::query(
        "UPDATE runtime_settings SET value=$2, version=version+1 WHERE name=$1 AND version=$3",
    )
    .bind(STAGING_KEY)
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
    Ok(appended)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn balances() -> BTreeMap<String, f64> {
        [("a".to_string(), 60.), ("b".to_string(), 40.)]
            .into_iter()
            .collect()
    }

    #[test]
    fn ratio_vector_splits_and_guards_empty() {
        let vector = ratio_vector(&balances());
        assert!((vector["a"] - 0.6).abs() < f64::EPSILON);
        assert!((vector["b"] - 0.4).abs() < f64::EPSILON);
        assert!(ratio_vector(&BTreeMap::new()).is_empty());
        assert!(ratio_vector(&[("a".to_string(), 0.)].into_iter().collect()).is_empty());
        assert!(ratio_vector(&[("a".to_string(), -5.)].into_iter().collect()).is_empty());
    }

    #[test]
    fn ratio_vector_ignores_negative_balances_and_bounds_shares() {
        let mixed: BTreeMap<String, f64> = [("a".to_string(), 10.), ("b".to_string(), -5.)]
            .into_iter()
            .collect();
        let vector = ratio_vector(&mixed);
        assert_eq!(vector.len(), 1);
        assert_eq!(vector["a"], 1.);
        let sum: f64 = vector.values().sum();
        assert!(sum <= 1. + f64::EPSILON);
    }

    #[test]
    fn staging_diffs_against_known_keys() {
        let previous = ProblemPassStaging {
            schema_version: 1,
            captured_at: 10.,
            items: vec![StagedProblemPass {
                receipt_key: "old".into(),
                task_id: "L-old".into(),
                ratio_vector: balances(),
                captured_at: 10.,
                confirmed: false,
                confirmed_points: 0.,
            }],
        };
        let staged = stage_new_passes(
            &previous,
            &[
                ("old".to_string(), "L-old".into()),
                ("new".to_string(), "L-new".into()),
            ],
            &balances(),
            100.,
        );
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].receipt_key, "new");
        assert!((staged[0].ratio_vector["a"] - 0.6).abs() < f64::EPSILON);
    }

    #[test]
    fn confirmation_expands_and_guards_bad_totals() {
        let item = StagedProblemPass {
            receipt_key: "k".into(),
            task_id: "L-t".into(),
            ratio_vector: ratio_vector(&balances()),
            captured_at: 10.,
            confirmed: false,
            confirmed_points: 0.,
        };
        let splits = expand_confirmation(&item, 100.);
        assert_eq!(splits.len(), 2);
        assert!((splits[0].1 - 60.).abs() < f64::EPSILON);
        assert!(expand_confirmation(&item, 0.).is_empty());
        assert!(expand_confirmation(&item, -1.).is_empty());
        let empty = StagedProblemPass {
            ratio_vector: BTreeMap::new(),
            ..item
        };
        assert!(expand_confirmation(&empty, 100.).is_empty());
    }

    #[test]
    fn switch_and_staging_round_trip() {
        assert!(!parse_problem_pass_switch(""));
        assert!(parse_problem_pass_switch(r#"{"enabled":true}"#));
        let staging = ProblemPassStaging {
            schema_version: 1,
            captured_at: 10.,
            items: vec![StagedProblemPass {
                receipt_key: "k".into(),
                task_id: "L-t".into(),
                ratio_vector: ratio_vector(&balances()),
                captured_at: 10.,
                confirmed: true,
                confirmed_points: 100.,
            }],
        };
        let back = ProblemPassStaging::read(&staging.to_value()).unwrap();
        assert_eq!(back.items.len(), 1);
        assert!(back.items[0].confirmed);
        assert_eq!(back.known_keys().into_iter().collect::<Vec<_>>(), vec!["k"]);
        assert!(ProblemPassStaging::read(&serde_json::json!({"schema_version": 99})).is_none());
        // A complete document carrying an unknown schema version is rejected.
        assert!(ProblemPassStaging::read(&serde_json::json!({
            "schema_version": 2, "captured_at": 0., "items": []
        }))
        .is_none());
    }
}
