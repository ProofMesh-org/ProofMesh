//! #507 S3-a: report-side logic toward the main site, following the #540
//! contract shape (`docs/INTERFACE_CONTRACT.md` §「Goldbach 贡献分与到账记录」,
//! historical commit `cd5326b`).
//!
//! v1 is the logic layer only: payload building (contribution units of
//! one-millionth, non-zero shares at least one unit, per-UID ceiling), the
//! `X-PM-Time` / `X-PM-Signature` HMAC-SHA256 signing scheme, response parsing
//! (`pending` / `no_credit` / `posted` with per-UID awards) and applying a
//! `posted` result into the internal ledger (idempotent per
//! `(desk, submission_id, uid)`), draining the staged pass without inventing
//! numbers. The HTTPS transport and the heartbeat batch land once the
//! main-site receiver is confirmed (alignment item 3 of
//! `tmp/507-s3-interface-plan.md`); this module never opens a socket.
//!
//! Amounts are authoritative on the main site: we ship weights, the main site
//! computes awards and rejects client-specified amounts (contract). A
//! `posted` award therefore becomes one `problem_pass` ledger event per UID;
//! `no_credit` resolves the batch with zero events (revocation); `pending`
//! keeps the batch for a later retry.

use crate::DataError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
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
/// positive shares round up to whole units with a floor of one.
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
        let scaled = (total_points * UNIT_SCALE).round();
        if scaled.is_finite() && scaled >= 0. && scaled <= u64::MAX as f64 {
            let total_units = scaled as u64;
            total = total_units;
            for (member_id, share) in shares {
                if !share.is_finite() || *share <= 0. {
                    continue;
                }
                let Some((uid, login)) = roster.get(member_id) else {
                    continue;
                };
                let exact = *share * total_units as f64;
                if !exact.is_finite() {
                    continue;
                }
                let units = (exact.round() as u64).max(1);
                members.push(DistributionMember {
                    uid: *uid,
                    login: login.clone(),
                    weight: units,
                });
            }
            // Conservation: the per-member floor of one must never push the
            // weight sum past the denominator (review blocking 2). If it does,
            // trim the largest weights until `sum(weight) <= total`.
            let mut weight_sum: u64 = members.iter().map(|member| member.weight).sum();
            while weight_sum > total_units {
                let Some(largest) = members
                    .iter_mut()
                    .filter(|member| member.weight > 1)
                    .max_by_key(|member| member.weight)
                else {
                    // Not even one unit per member fits the denominator: fall
                    // back to an empty allocation instead of violating the
                    // conservation invariant.
                    members.clear();
                    break;
                };
                largest.weight -= 1;
                weight_sum -= 1;
            }
            members.sort_by_key(|member| member.uid);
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
        "no_credit" => Ok(ReportOutcome::NoCredit),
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
    let row: Option<String> =
        sqlx::query_scalar("SELECT value FROM runtime_settings WHERE name=$1")
            .bind(REPORT_SWITCH_KEY)
            .fetch_optional(pool.pool())
            .await?;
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

/// Apply one distributions verdict: `posted` appends one `problem_pass`
/// event per known award UID under the shared settle key
/// (`{submission_id}:settle:{member_id}`, idempotent against the manual
/// confirm path) and drains the staged pass; `no_credit` drains with zero
/// events; `pending` changes nothing. Requires both the report switch and the
/// ledger switch: with the ledger off the whole apply is a no-op
/// ([`ApplyOutcome::NotApplied`]), so a batch is never resolved without its
/// awards being recorded.
pub async fn apply_report_result(
    pool: &crate::PgPoolHandle,
    desk: &str,
    submission_id: &str,
    outcome: &ReportOutcome,
    roster: &Roster,
    now: f64,
) -> Result<ApplyOutcome, DataError> {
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
    // the same receipt advisory lock as confirm_problem_pass: the manual and
    // report paths serialize on (schema, submission_id) and cannot mix (A5).
    let mut tx = pool.begin_read_write().await?;
    sqlx::query(
        "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident(current_schema()),true)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext(current_schema()), hashtext($1))")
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
        .position(|item| item.receipt_key == submission_id)
    else {
        return Err(DataError::NotFound(format!(
            "staged problem pass {submission_id:?} not found"
        )));
    };
    let frozen_members: std::collections::BTreeSet<String> =
        doc.items[index].ratio_vector.keys().cloned().collect();
    let expected: BTreeMap<u64, String> = roster
        .iter()
        .filter(|(member, _)| frozen_members.contains(*member))
        .map(|(member, (uid, _))| (*uid, member.clone()))
        .collect();
    let already_confirmed = doc.items[index].confirmed;
    let previously_confirmed_points = doc.items[index].confirmed_points;
    let previously_verdict = doc.items[index].confirmed_verdict.clone();
    let mut awarded_points = 0f64;
    if let ReportOutcome::Posted { awards } = outcome {
        let mut seen = std::collections::BTreeSet::new();
        for (uid, units) in awards {
            if !seen.insert(*uid) {
                return Err(DataError::Decode("duplicate award uid".into()));
            }
            if !expected.contains_key(uid) {
                return Err(DataError::Query(
                    "distribution response names a UID that was not requested".into(),
                ));
            }
            awarded_points += *units as f64;
        }
        if seen.len() != expected.len() {
            return Err(DataError::Query(
                "distribution response omits a requested member UID".into(),
            ));
        }
        if already_confirmed {
            // Replay: compare the incoming per-UID awards against the recorded
            // ledger rows and the winning verdict — any divergence is a loud
            // conflict, never a silent overwrite (review blocking 1).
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
            for (uid, units) in awards {
                let Some(member_id) = expected.get(uid) else {
                    continue;
                };
                let key = format!("{submission_id}:settle:{member_id}");
                let stored: Option<(String, f64)> = sqlx::query_as(
                    "SELECT source, points FROM internal_score_events WHERE idempotency_key=$1",
                )
                .bind(&key)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((source, stored_points)) = stored else {
                    return Err(DataError::Conflict(
                        "confirmed batch is missing a recorded member award".into(),
                    ));
                };
                if source != "problem_pass" || (stored_points - *units as f64).abs() > 1e-9 {
                    return Err(DataError::Conflict(
                        "confirmed report batch replayed with different per-member awards".into(),
                    ));
                }
            }
            tx.commit().await?;
            return Ok(ApplyOutcome::Applied);
        }
        for (uid, units) in awards {
            let Some(member_id) = expected.get(uid) else {
                continue;
            };
            let points = *units as f64;
            if !points.is_finite() || points < 0. {
                return Err(DataError::Query("invalid report award".into()));
            }
            let key = format!("{submission_id}:settle:{member_id}");
            let inserted = sqlx::query(
                "INSERT INTO internal_score_events
                    (event_id, source, member_id, subject, points, ratio_snapshot,
                     reversal_of, idempotency_key, created_at)
                 VALUES (gen_random_uuid()::text, 'problem_pass', $1, $2, $3, NULL, NULL, $4, $5)
                 ON CONFLICT (idempotency_key) DO NOTHING",
            )
            .bind(member_id)
            .bind(format!("{desk}:{submission_id}"))
            .bind(points)
            .bind(&key)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 1 {
                continue;
            }
            let stored: Option<(String, String, String, f64, Option<f64>)> = sqlx::query_as(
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
                && stored_subject == format!("{desk}:{submission_id}")
                && stored_points == points
                && stored_ratio.is_none();
            if !identical {
                return Err(DataError::Conflict(
                    "score ledger idempotency conflict on report settle key".into(),
                ));
            }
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
        // Older documents carry no confirmed_verdict: verify no ledger rows
        // were recorded for this batch's members instead.
        for member_id in expected.values() {
            let key = format!("{submission_id}:settle:{member_id}");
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
        _ => "no_credit".to_owned(),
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
