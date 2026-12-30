//! Status decoding, receipt authentication, and request binding.

use super::formal;
use super::{
    extract_peak_rss_mb_from_map, is_valid_verifier_identifier, ExhaustionReason, TrustedJobStatus,
    VerifierRequestEnvelope, SIGNING_DOMAIN,
};
use crate::verifier::is_lean_verified_proof_capability;
use hmac::{Hmac, Mac};
use pm_domain::DomainError;
use serde_json::Value;
use sha2::Sha256;

fn valid_lease_id(value: &str) -> bool {
    value.strip_prefix("lease-").is_some_and(|seq| {
        seq.len() == 16
            && seq
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && seq != "0000000000000000"
    })
}

/// Verifies a `/v1/status` response from `pm-verifier-server` against the
/// expected 11-field request, trusted worker identity, and HMAC-SHA256 signing
/// keys (primary + optional rotated fallback keys).
pub fn verify_signed_status(
    view: &Value,
    expected_request: &VerifierRequestEnvelope,
    keys: &[&str],
    expected_worker_id: &str,
) -> Result<TrustedJobStatus, DomainError> {
    verify_signed_status_with_pmev_keys(view, expected_request, keys, &[], expected_worker_id)
}

/// Verifies a `/v1/status` response supporting both primary/fallback receipt
/// keys (`PM_VERIFY_RECEIPT_KEY` + `PM_VERIFY_RECEIPT_FALLBACK_KEYS`) and
/// optional independent PMEV grayscale receipt keys (`PM_PMEV_RECEIPT_KEYS` for
/// Xi'an PMEV `lean4:l1` and `lean4:dag-l2` lanes).
pub fn verify_signed_status_with_pmev_keys(
    view: &Value,
    expected_request: &VerifierRequestEnvelope,
    keys: &[&str],
    pmev_keys: &[&str],
    expected_worker_id: &str,
) -> Result<TrustedJobStatus, DomainError> {
    let expected_val = serde_json::to_value(expected_request)
        .map_err(|err| DomainError::Internal(format!("serialize expected request: {err}")))?;
    if view["request"] != expected_val {
        return Err(DomainError::Internal(
            "external verifier status request binding mismatch".into(),
        ));
    }
    let state = view["state"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing state".into()))?;
    match state {
        "queued" | "leased" if view["signed"].is_null() => {
            return Ok(TrustedJobStatus::Pending {
                state: state.to_owned(),
            });
        }
        "exhausted" if expected_request.request_id.starts_with(formal::PREFIX) => {
            // An unsigned timeout cannot stand in for the center's decision.
            // Use the existing unconfirmed-proof and late-receipt path.
            return Err(DomainError::ServiceUnavailable(
                "formal compute ended without an authenticated decision".into(),
            ));
        }
        "exhausted" if view["signed"].is_null() => {
            let attempts = view["attempts"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok());
            // Status omits attempt history. A positive count alone cannot prove lease expiry.
            let reason = match view["scheduling"]["reason"].as_str() {
                Some("queue_wait_timeout") => Some(ExhaustionReason::QueueWaitTimeout),
                Some("lease_expired") => Some(ExhaustionReason::LeaseExpired),
                _ => None,
            };
            return Ok(if attempts.is_some() || reason.is_some() {
                TrustedJobStatus::ExhaustedWithDetails { attempts, reason }
            } else {
                TrustedJobStatus::Exhausted
            });
        }
        "completed" if expected_request.capability == "lean4:l1-draft" => {
            if !view["signed"].is_null() {
                return Err(DomainError::Internal(
                    "draft verification status must never carry a signed receipt".into(),
                ));
            }
            let draft = view["draft_result"].as_object().ok_or_else(|| {
                DomainError::Internal("external verifier missing draft_result".into())
            })?;
            let outcome = draft
                .get("outcome")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    DomainError::Internal("external verifier draft_result missing outcome".into())
                })?
                .to_owned();
            let failure_class = draft
                .get("failure_class")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let detail = draft
                .get("detail")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let worker_id = draft
                .get("worker_id")
                .and_then(Value::as_str)
                .filter(|id| is_valid_verifier_identifier(id))
                .map(ToOwned::to_owned);
            let peak_rss_mb = extract_peak_rss_mb_from_map(draft);
            return Ok(TrustedJobStatus::DraftCompleted {
                outcome,
                failure_class,
                detail,
                worker_id,
                peak_rss_mb,
            });
        }
        "completed" => {}
        _ => {
            return Err(DomainError::Internal(
                "external verifier returned unexpected state".into(),
            ));
        }
    }
    let payload = view["signed"]["payload"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing signed payload".into()))?;
    let mac_hex = view["signed"]["mac"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier missing signed mac".into()))?;
    let tag = hex::decode(mac_hex)
        .map_err(|_| DomainError::Internal("external verifier returned invalid mac hex".into()))?;

    let verify_with = |candidate_keys: &[&str]| -> bool {
        candidate_keys.iter().any(|key| {
            Hmac::<Sha256>::new_from_slice(key.as_bytes()).is_ok_and(|mut mac| {
                mac.update(SIGNING_DOMAIN);
                mac.update(payload.as_bytes());
                mac.verify_slice(&tag).is_ok()
            })
        })
    };
    let primary_authenticated = verify_with(keys);
    let pmev_authenticated = verify_with(pmev_keys);
    if !primary_authenticated && !pmev_authenticated {
        return Err(DomainError::Internal(
            "external verifier receipt HMAC authentication failed".into(),
        ));
    }

    let receipt: Value = serde_json::from_str(payload).map_err(|_| {
        DomainError::Internal("external verifier signed payload is not JSON".into())
    })?;
    if expected_request.request_id.starts_with(formal::PREFIX)
        && (!formal::valid_decision(&receipt)
            || !pmev_keys.iter().any(|key| {
                !keys.contains(key)
                    && formal::matches_signer(expected_request, &receipt, key)
                    && verify_with(&[*key])
            }))
    {
        return Err(DomainError::Internal(
            "formal receipt signer or decision binding mismatch".into(),
        ));
    }
    let fields = expected_val
        .as_object()
        .ok_or_else(|| DomainError::Internal("expected request is not an object".into()))?;
    let wildcard_pool = (expected_worker_id == "*"
        || pmev_authenticated
        || expected_request.capability == pm_domain::PMEV_DAG_L2_CAPABILITY)
        && is_lean_verified_proof_capability(&expected_request.capability);
    let worker_matches = if wildcard_pool {
        receipt["worker_id"]
            .as_str()
            .is_some_and(is_valid_verifier_identifier)
    } else {
        receipt["worker_id"].as_str() == Some(expected_worker_id)
    };
    if fields.len() != 11
        || !fields.iter().all(|(k, v)| receipt.get(k) == Some(v))
        || !worker_matches
        || receipt["epoch"].as_u64().unwrap_or(0) == 0
        || !receipt["lease_id"].as_str().is_some_and(valid_lease_id)
        || !matches!(receipt["attempt"].as_u64(), Some(1..=0xffff_ffff))
        || !(receipt["failure_class"].is_null() || receipt["failure_class"].is_string())
        || receipt["attempt"] != view["attempts"]
    {
        return Err(DomainError::Internal(
            "external verifier receipt binding mismatch".into(),
        ));
    }

    let outcome = receipt["outcome"]
        .as_str()
        .ok_or_else(|| DomainError::Internal("external verifier receipt missing outcome".into()))?
        .to_owned();
    let trusted = receipt["trusted"]
        .as_bool()
        .ok_or_else(|| DomainError::Internal("external verifier receipt missing trusted".into()))?;
    let failure_class = receipt["failure_class"].as_str().map(ToOwned::to_owned);

    let verified = match (outcome.as_str(), trusted, failure_class.as_deref()) {
        // Lab Runner passes are valid experiment outcomes, not verified proofs.
        ("passed", true, None) => {
            is_lean_verified_proof_capability(&expected_request.capability)
                || (expected_request.capability == "lean4:closure-v1"
                    && receipt["detail"]
                        .as_str()
                        .and_then(|d| d.strip_prefix("sha256:"))
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())))
        }
        ("failed", true, Some("proof_rejected")) => false,
        ("not_run", false, None)
        | (
            "infra_fault",
            _,
            Some("resource_limit" | "timeout" | "environment" | "invalid_input"),
        ) => false,
        _ => {
            return Err(DomainError::Internal(
                "external verifier receipt has invalid outcome/trust combination".into(),
            ));
        }
    };

    Ok(TrustedJobStatus::Completed {
        outcome,
        trusted,
        failure_class,
        verified,
        receipt_json: receipt,
    })
}
