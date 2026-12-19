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

mod settlement;

pub use settlement::apply_report_result;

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
