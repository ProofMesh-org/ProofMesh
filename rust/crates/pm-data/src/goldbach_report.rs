//! #507 S3-a: report-side logic toward the main site, following the #540
//! contract shape (`docs/INTERFACE_CONTRACT.md` §「Goldbach 贡献分与到账记录」,
//! historical commit `cd5326b`).
//!
//! v1 is the logic layer only: payload building (contribution units of
//! one-millionth, non-zero shares at least one unit, conserved total), the
//! `X-PM-Time` / `X-PM-Signature` HMAC-SHA256 signing scheme, response parsing
//! (`pending` / `no_credit` / `posted` with per-UID awards) and applying a
//! `posted` result into the internal ledger (idempotent per
//! `(desk, submission_id, member)`), draining the staged pass without inventing
//! numbers. The HTTPS transport and the heartbeat batch land once the
//! main-site receiver is confirmed (alignment item 3 of
//! `tmp/507-s3-interface-plan.md`); this module never opens a socket.
//!
//! Amounts are authoritative on the main site: we ship weights, the main site
//! computes awards and rejects client-specified amounts (contract). A
//! `posted` award therefore becomes one `problem_pass` ledger event per UID;
//! `reversed` reverses every booked settlement event of the batch (the net
//! balance returns to zero) and keeps the last posted total as history, while
//! a later corrected `posted` verdict settles again under a new generation of
//! settle keys; `no_credit` resolves the batch with zero events (revocation);
//! `pending` keeps the batch for a later retry.

use crate::DataError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeMap;

pub const REPORT_SWITCH_KEY: &str = "goldbach_report_enabled";
pub const DISTRIBUTIONS_PATH: &str = "/api/internal/proofmesh/distributions";
pub const HEARTBEAT_PATH: &str = "/api/internal/proofmesh/heartbeat";
/// Contribution unit scale: amounts ship as integers of 1e-6 points.
pub const UNIT_SCALE: f64 = 1_000_000.;
/// Version tag of the distributions request/response contract (A1).
pub const REPORT_CONTRACT_VERSION: u32 = 1;
const HMAC_BLOCK: usize = 64;

/// One member row of a distributions payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DistributionMember {
    pub uid: u64,
    pub login: String,
    /// Share of the batch in contribution units (1e-6 points).
    pub weight: u64,
}

/// A `/api/internal/proofmesh/distributions` request body.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DistributionPayload {
    /// Explicit wire-contract version for the distributions channel (A1).
    /// Weights are 1e-6-point integers; awards returned by the main site are
    /// whole points. Anything incompatible must bump this and be negotiated.
    pub contract_version: u32,
    pub desk: String,
    pub gap: String,
    pub submission_id: String,
    pub run_id: u64,
    pub version: u64,
    /// Batch total (full denominator) in contribution units. The sum of
    /// `members[].weight` is never greater than this: unbound members' shares
    /// stay reserved here even though they carry no uid row (review A2).
    pub total: u64,
    pub members: Vec<DistributionMember>,
}

/// member_id -> (GitHub uid, login). Members missing from the roster are
/// unbound: they contribute to the denominator in later refinements and are
/// omitted from v1 members (never invented).
pub type Roster = BTreeMap<String, (u64, String)>;

/// The batch identity of one distributions request (contract fields).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchIdentity {
    pub desk: String,
    pub gap: String,
    pub submission_id: String,
    pub run_id: u64,
    pub version: u64,
}

/// Build the distributions payload from a frozen share vector. Invalid or
/// non-positive totals yield an empty member list; zero shares are dropped;
/// positive shares round to whole units with a floor of one, then the weights
/// are trimmed so `sum(weight) <= total` (conservation).
pub fn build_distribution_payload(
    identity: &BatchIdentity,
    total_points: f64,
    shares: &BTreeMap<String, f64>,
    roster: &Roster,
) -> DistributionPayload {
    let mut members: Vec<DistributionMember> = Vec::new();
    let mut total: u64 = 0;
    if total_points.is_finite() && total_points > 0. {
        // The full denominator stays fixed at round(total_points * scale):
        // unbound members' shares keep their weight reserved here even though
        // they have no uid row in `members` (review A2). Round, do not ceil:
        // 0.07 * 1e7 is 700000.0000000001 in f64 and must stay 700000.
        // `i64::MAX as f64` is exactly 2^63, safely below u64::MAX (whose f64
        // rounding to 2^64 would wrap `as u64`); totals at/above are refused.
        let scaled = (total_points * UNIT_SCALE).round();
        if scaled.is_finite() && scaled >= 0. && scaled <= i64::MAX as f64 {
            let total_units = scaled as u64;
            let mut candidates: Vec<DistributionMember> = Vec::new();
            let mut shares_valid = true;
            for (member_id, share) in shares {
                if !share.is_finite() || *share < 0. || *share > 1.0 {
                    shares_valid = false;
                    break;
                }
                if *share == 0. {
                    continue;
                }
                let Some((uid, login)) = roster.get(member_id) else {
                    continue;
                };
                let exact = *share * total_units as f64;
                if !exact.is_finite() || exact < 0. {
                    shares_valid = false;
                    break;
                }
                let units = (exact.round() as u64).max(1);
                candidates.push(DistributionMember {
                    uid: *uid,
                    login: login.clone(),
                    weight: units,
                });
            }
            // Conservation: `sum(weight) <= total`. The `max(1)` floor can push
            // the sum past the denominator; trim the largest weights in bulk so
            // a corrupt (non-normalized) input can never cause a huge loop.
            let mut kept = shares_valid;
            if kept {
                let weight_sum: u128 = candidates.iter().map(|m| m.weight as u128).sum();
                let total_u = total_units as u128;
                if weight_sum > total_u {
                    let mut excess = weight_sum - total_u;
                    let mut order: Vec<usize> = (0..candidates.len()).collect();
                    order.sort_by(|a, b| candidates[*b].weight.cmp(&candidates[*a].weight));
                    for idx in order {
                        if excess == 0 {
                            break;
                        }
                        let take = ((candidates[idx].weight - 1) as u128).min(excess);
                        candidates[idx].weight -= take as u64;
                        excess -= take;
                    }
                    if excess > 0 {
                        // Not even one unit per member fits the denominator.
                        kept = false;
                    }
                }
            }
            if kept {
                candidates.sort_by_key(|member| member.uid);
                if !candidates.is_empty() {
                    total = total_units;
                    members = candidates;
                }
            }
        }
    }
    DistributionPayload {
        contract_version: REPORT_CONTRACT_VERSION,
        desk: identity.desk.clone(),
        gap: identity.gap.clone(),
        submission_id: identity.submission_id.clone(),
        run_id: identity.run_id,
        version: identity.version,
        total,
        members,
    }
}

/// HMAC-SHA256 over the contract message (`method\npath\ntime\nbody`),
/// hand-rolled on `sha2` (ipad/opad construction) to keep the dependency set
/// closed for `--locked` builds. Known-answer tested against RFC 4231.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut key_bytes: Vec<u8> = if key.len() > HMAC_BLOCK {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    key_bytes.resize(HMAC_BLOCK, 0);
    let inner_key: Vec<u8> = key_bytes.iter().map(|byte| byte ^ 0x36).collect();
    let outer_key: Vec<u8> = key_bytes.iter().map(|byte| byte ^ 0x5c).collect();
    let mut inner = Sha256::new();
    inner.update(&inner_key);
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&outer_key);
    outer.update(inner_hash);
    outer
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `X-PM-Time` and `X-PM-Signature` header values for one request body.
pub fn sign_headers(
    secret: &[u8],
    method: &str,
    path: &str,
    unix_time: u64,
    body: &str,
) -> (String, String) {
    let message = format!("{method}\n{path}\n{unix_time}\n{body}");
    (
        unix_time.to_string(),
        hmac_sha256_hex(secret, message.as_bytes()),
    )
}

/// The main site's verdict for one distributions batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    /// Unsettled: retry later, keep the batch.
    Pending,
    /// Explicit revocation: resolve the batch with zero events.
    NoCredit,
    /// Settled: per-UID awards in whole points (the receiver's unit).
    Posted { awards: Vec<(u64, u64)> },
    /// The receiver reversed an earlier posted batch: reverse every booked
    /// settlement event so the batch nets to zero, record the reversed state
    /// and drain the pass so the uploader stops retrying. A later corrected
    /// `posted` verdict for the same batch settles again against the reversed
    /// baseline.
    Reversed,
}

/// Parse a distributions response body. Anything missing, unknown or
/// non-integer is a decode error, never a silent zero.
pub fn parse_report_response(body: &Value) -> Result<ReportOutcome, DataError> {
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| DataError::Decode("missing report status".into()))?;
    match status {
        "pending" => Ok(ReportOutcome::Pending),
        "no_credit" => {
            // Contract: a revocation must carry an explicit empty awards list
            // (or none); a no_credit response naming awards is invalid.
            if let Some(awards) = body.get("awards") {
                match awards {
                    Value::Array(items) if items.is_empty() => {}
                    _ => {
                        return Err(DataError::Decode(
                            "no_credit response carries awards".into(),
                        ))
                    }
                }
            }
            Ok(ReportOutcome::NoCredit)
        }
        "posted" => {
            let awards = body
                .get("awards")
                .and_then(Value::as_array)
                .ok_or_else(|| DataError::Decode("posted without awards".into()))?;
            let mut parsed = Vec::with_capacity(awards.len());
            for award in awards {
                let uid = award
                    .get("uid")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| DataError::Decode("award without uid".into()))?;
                let points = award
                    .get("points")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| DataError::Decode("award without integer points".into()))?;
                parsed.push((uid, points));
            }
            Ok(ReportOutcome::Posted { awards: parsed })
        }
        "reversed" => Ok(ReportOutcome::Reversed),
        other => Err(DataError::Decode(format!("unknown report status {other}"))),
    }
}

/// Parse the report switch document; anything missing or malformed stays off.
pub fn parse_report_switch(value: &str) -> bool {
    serde_json::from_str::<Value>(value)
        .ok()
        .and_then(|doc| doc.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub async fn report_enabled(pool: &crate::PgPoolHandle) -> Result<bool, DataError> {
    let row = setting_value(pool, REPORT_SWITCH_KEY).await?;
    Ok(row.as_deref().map(parse_report_switch).unwrap_or(false))
}

/// Result of applying one distributions verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// The verdict settled: awards booked (`posted`) or the batch settled with
    /// zero credit (`no_credit`), and the staged item drained.
    Applied,
    /// A gate (report or ledger switch) refused the verdict, or the verdict
    /// carries nothing to settle (`pending`); nothing was written, so callers
    /// must not treat the batch as settled.
    NotApplied,
}

pub const SIGNER_UID_KEY: &str = "proofmesh_report_signer_uid";
pub const RECEIVER_URL_KEY: &str = "proofmesh_receiver_url";

async fn setting_value(pool: &crate::PgPoolHandle, key: &str) -> Result<Option<String>, DataError> {
    Ok(
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(key)
            .fetch_optional(pool.pool())
            .await?,
    )
}

/// Tolerate a setting stored as a JSON string (e.g. `"https://..."` with the
/// quotes) as well as a bare value, so a mis-typed operator edit does not
/// silently disable the transport.
fn unwrap_setting(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
            return inner.trim().to_string();
        }
    }
    trimmed.to_string()
}

/// The per-member signing uid configured for the transport loop.
pub async fn signer_uid(pool: &crate::PgPoolHandle) -> Result<Option<u64>, DataError> {
    Ok(setting_value(pool, SIGNER_UID_KEY)
        .await?
        .map(|value| unwrap_setting(&value))
        .and_then(|value| value.parse().ok()))
}

/// The configured receiver base URL (no trailing slash enforced here).
pub async fn receiver_url(pool: &crate::PgPoolHandle) -> Result<Option<String>, DataError> {
    Ok(setting_value(pool, RECEIVER_URL_KEY)
        .await?
        .map(|value| unwrap_setting(&value))
        .filter(|value| !value.is_empty()))
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SAMPLE_BODY: &str = "{\"desk\":\"D1\",\"gap\":\"G1\",\"submission_id\":\"S1\",\"run_id\":7,\"version\":1,\"total\":3,\"members\":[{\"uid\":101,\"login\":\"a\",\"weight\":2},{\"uid\":102,\"login\":\"b\",\"weight\":1}]}";

    #[test]
    fn hmac_matches_known_answers() {
        // RFC 4231 cases 1 and 2, plus the signing-scheme sample; expected
        // values generated with Python's stdlib hmac (independent impl).
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let (time, signature) = sign_headers(
            b"secret",
            "POST",
            DISTRIBUTIONS_PATH,
            1_765_756_800,
            SAMPLE_BODY,
        );
        assert_eq!(time, "1765756800");
        assert_eq!(
            signature,
            "ffa080c209b7f114d788e1011e30a988fb67b147a626c1ae550a2da8e00657dc"
        );
    }

    #[test]
    fn unwrap_setting_tolerates_json_strings_and_bare_values() {
        // A bare value passes through trimmed.
        assert_eq!(
            unwrap_setting("https://example.test"),
            "https://example.test"
        );
        assert_eq!(unwrap_setting("  42  "), "42");
        // A JSON-string-wrapped value is unwrapped so a mis-typed operator edit
        // (stored with the quotes) still yields the intended setting.
        assert_eq!(
            unwrap_setting("\"https://example.test\""),
            "https://example.test"
        );
        assert_eq!(unwrap_setting("\" 42 \""), "42");
        // A quoted string with an escape still decodes.
        assert_eq!(unwrap_setting("\"a\\nb\""), "a\nb");
        // A lone quote or an empty value is left as-is (not a JSON string).
        assert_eq!(unwrap_setting("\""), "\"");
        assert_eq!(unwrap_setting(""), "");
    }

    #[test]
    fn hmac_handles_long_keys() {
        // Keys longer than the block size are hashed first (standard HMAC).
        let long_key = vec![0xa5; 200];
        assert_eq!(
            hmac_sha256_hex(&long_key, b"message"),
            hmac_sha256_hex(Sha256::digest(long_key.clone()).as_slice(), b"message")
        );
    }

    #[test]
    fn payload_units_round_up_with_floor_of_one() {
        let roster: Roster = [("m-a".to_string(), (101, "a".to_string()))]
            .into_iter()
            .collect();
        let shares: BTreeMap<String, f64> = [("m-a".to_string(), 0.5), ("m-b".to_string(), 0.5)]
            .into_iter()
            .collect();
        let identity = BatchIdentity {
            desk: "D1".to_string(),
            gap: "G1".to_string(),
            submission_id: "S1".to_string(),
            run_id: 7,
            version: 1,
        };
        let payload = build_distribution_payload(&identity, 10.0, &shares, &roster);
        // m-b is unbound: omitted from members, never invented, while the full
        // denominator keeps its reserved share (review A2).
        assert_eq!(payload.members.len(), 1);
        assert_eq!(payload.members[0].uid, 101);
        assert_eq!(payload.members[0].weight, 5_000_000);
        assert_eq!(payload.total, 10_000_000);

        // Rounding happens once and exactly: 0.07 * 1e7 is 700000.0000000001
        // in f64 and must not ceiling to 700001.
        let roster7: Roster = [
            ("m-a".to_string(), (101, "a".to_string())),
            ("m-b".to_string(), (102, "b".to_string())),
        ]
        .into_iter()
        .collect();
        let shares7: BTreeMap<String, f64> = [("m-a".to_string(), 0.07), ("m-b".to_string(), 0.93)]
            .into_iter()
            .collect();
        let exact = build_distribution_payload(&identity, 10.0, &shares7, &roster7);
        assert_eq!(exact.members[0].weight, 700_000);
        assert_eq!(exact.members[1].weight, 9_300_000);

        let tiny: BTreeMap<String, f64> = [
            ("m-a".to_string(), 0.000_000_01),
            ("m-b".to_string(), 0.999_999_99),
        ]
        .into_iter()
        .collect();
        let payload = build_distribution_payload(&identity, 1.0, &tiny, &roster);
        assert_eq!(payload.members[0].weight, 1); // non-zero share: at least one unit
        assert_eq!(payload.members[0].uid, 101);
    }

    #[test]
    fn payload_refuses_overflow_and_trims_conservatively() {
        let roster: Roster = [
            ("m-a".to_string(), (101, "a".to_string())),
            ("m-b".to_string(), (102, "b".to_string())),
        ]
        .into_iter()
        .collect();
        let identity = BatchIdentity {
            desk: "D".into(),
            gap: "G".into(),
            submission_id: "S".into(),
            run_id: 1,
            version: 1,
        };
        let half: BTreeMap<String, f64> = [("m-a".to_string(), 0.5), ("m-b".to_string(), 0.5)]
            .into_iter()
            .collect();
        // 2^64 units cannot be represented as u64: must be refused, never wrap.
        let huge_points = (u64::MAX as f64) / UNIT_SCALE;
        let huge = build_distribution_payload(&identity, huge_points, &half, &roster);
        assert!(huge.members.is_empty());
        assert_eq!(huge.total, 0);
        // A non-normalized share (> 1.0) invalidates the allocation.
        let bad: BTreeMap<String, f64> = [("m-a".to_string(), 1.5)].into_iter().collect();
        assert!(build_distribution_payload(&identity, 10.0, &bad, &roster)
            .members
            .is_empty());
        // One micro-point = 1 unit, two positive members at floor 1 exceed the
        // denominator: refuse instead of violating conservation.
        let two: BTreeMap<String, f64> = [("m-a".to_string(), 0.4), ("m-b".to_string(), 0.6)]
            .into_iter()
            .collect();
        let tiny = build_distribution_payload(&identity, 0.000_001, &two, &roster);
        assert_eq!(tiny.total, 0);
        assert!(tiny.members.is_empty());
        // Valid split: sum(weight) <= total.
        let ok = build_distribution_payload(&identity, 10.0, &half, &roster);
        let sum: u64 = ok.members.iter().map(|m| m.weight).sum();
        assert!(sum <= ok.total);
        // Shares summing above 1.0 are trimmed down to the denominator without
        // a huge loop.
        let over: BTreeMap<String, f64> = [("m-a".to_string(), 0.9), ("m-b".to_string(), 0.9)]
            .into_iter()
            .collect();
        let trimmed = build_distribution_payload(&identity, 10.0, &over, &roster);
        let sum: u64 = trimmed.members.iter().map(|m| m.weight).sum();
        assert!(sum <= trimmed.total);
        assert_eq!(trimmed.total, 10_000_000);
    }

    #[test]
    fn no_credit_with_awards_is_rejected() {
        assert_eq!(
            parse_report_response(&json!({"status": "no_credit", "awards": []})).unwrap(),
            ReportOutcome::NoCredit
        );
        assert!(parse_report_response(
            &json!({"status": "no_credit", "awards": [{"uid": 101, "points": 5}]})
        )
        .is_err());
        assert!(parse_report_response(&json!({"status": "no_credit", "awards": "x"})).is_err());
    }

    #[test]
    fn payload_drops_invalid_totals_and_zero_shares() {
        let roster: Roster = BTreeMap::new();
        let shares: BTreeMap<String, f64> =
            [("m-a".to_string(), 0.0), ("m-b".to_string(), f64::NAN)]
                .into_iter()
                .collect();
        let identity = BatchIdentity {
            desk: "D".to_string(),
            gap: "G".to_string(),
            submission_id: "S".to_string(),
            run_id: 0,
            version: 0,
        };
        assert!(
            build_distribution_payload(&identity, 10.0, &shares, &roster)
                .members
                .is_empty()
        );
        assert!(
            build_distribution_payload(&identity, -1.0, &shares, &roster)
                .members
                .is_empty()
        );
    }

    #[test]
    fn response_parses_the_three_verdicts() {
        assert_eq!(
            parse_report_response(&json!({"status": "pending"})).unwrap(),
            ReportOutcome::Pending
        );
        assert_eq!(
            parse_report_response(&json!({"status": "no_credit"})).unwrap(),
            ReportOutcome::NoCredit
        );
        assert_eq!(
            parse_report_response(
                &json!({"status": "posted", "awards": [{"uid": 101, "points": 5}]})
            )
            .unwrap(),
            ReportOutcome::Posted {
                awards: vec![(101, 5)]
            }
        );
        assert!(parse_report_response(&json!({"status": "weird"})).is_err());
        assert!(parse_report_response(&json!({"status": "posted"})).is_err());
        assert!(
            parse_report_response(&json!({"status": "posted", "awards": [{"points": 5}]})).is_err()
        );
        assert!(parse_report_response(&json!({})).is_err());
    }

    #[test]
    fn report_switch_stays_off_by_default() {
        assert!(!parse_report_switch("{}"));
        assert!(!parse_report_switch("not json"));
        assert!(!parse_report_switch("{\"enabled\": \"yes\"}"));
        assert!(parse_report_switch("{\"enabled\": true}"));
    }
}
