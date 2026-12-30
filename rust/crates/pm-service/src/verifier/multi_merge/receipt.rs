use hmac::{Hmac, Mac};
use pm_domain::{
    are_standard_lean_axioms, DomainError, MultiMergeReceiptPayload, SignedMultiMergeReceipt,
    MULTI_MERGE_SIGNING_DOMAIN,
};
use serde_json::Value;
use sha2::Sha256;
use std::collections::BTreeMap;

type HmacSha256 = Hmac<Sha256>;

fn canonicalize_value(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k, canonicalize_value(val));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(canonicalize_value).collect()),
        other => other,
    }
}

/// Encodes `payload` as canonical sorted-key compact JSON.
pub fn canonical_multi_merge_payload(
    payload: &MultiMergeReceiptPayload,
) -> Result<String, DomainError> {
    let val = serde_json::to_value(payload)
        .map_err(|e| DomainError::Internal(format!("serialize multi-merge receipt: {e}")))?;
    serde_json::to_string(&canonicalize_value(val))
        .map_err(|e| DomainError::Internal(format!("encode canonical multi-merge receipt: {e}")))
}

fn compute_mac_hex(key: &str, canonical_payload: &str) -> Result<String, DomainError> {
    let mut mac = HmacSha256::new_from_slice(key.as_bytes())
        .map_err(|e| DomainError::Internal(format!("init multi-merge HMAC: {e}")))?;
    mac.update(MULTI_MERGE_SIGNING_DOMAIN);
    mac.update(canonical_payload.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Signs a multi-file merge receipt with `PM_MULTI_MERGE_RECEIPT_KEY`.
pub fn sign_multi_merge_receipt(
    payload: &MultiMergeReceiptPayload,
    key: &str,
) -> Result<SignedMultiMergeReceipt, DomainError> {
    let canonical = canonical_multi_merge_payload(payload)?;
    let mac = compute_mac_hex(key, &canonical)?;
    Ok(SignedMultiMergeReceipt {
        payload: canonical,
        mac,
    })
}

/// Verifies HMAC-SHA256 signature (supporting key rotation fallbacks), strict
/// canonical JSON encoding, schema version, outcome/failure tuple, and standard
/// axiom subset for `passed` receipts.
pub fn verify_multi_merge_receipt(
    signed: &SignedMultiMergeReceipt,
    primary_key: &str,
    fallback_keys: &[String],
) -> Result<MultiMergeReceiptPayload, DomainError> {
    let mac_bytes = hex::decode(signed.mac.trim())
        .map_err(|_| DomainError::Unauthorized("invalid multi-merge receipt mac hex".into()))?;
    if mac_bytes.len() != 32 {
        return Err(DomainError::Unauthorized(
            "invalid multi-merge receipt mac length".into(),
        ));
    }

    let mut verified = false;
    for key in std::iter::once(primary_key).chain(fallback_keys.iter().map(String::as_str)) {
        let mut mac = HmacSha256::new_from_slice(key.as_bytes())
            .map_err(|e| DomainError::Internal(format!("init multi-merge HMAC: {e}")))?;
        mac.update(MULTI_MERGE_SIGNING_DOMAIN);
        mac.update(signed.payload.as_bytes());
        if mac.verify_slice(&mac_bytes).is_ok() {
            verified = true;
            break;
        }
    }
    if !verified {
        return Err(DomainError::Unauthorized(
            "multi-merge receipt HMAC verification failed".into(),
        ));
    }

    let payload: MultiMergeReceiptPayload = serde_json::from_str(&signed.payload).map_err(|e| {
        DomainError::BadRequest(format!("invalid multi-merge receipt payload: {e}"))
    })?;
    let expected_canonical = canonical_multi_merge_payload(&payload)?;
    if signed.payload != expected_canonical {
        return Err(DomainError::BadRequest(
            "multi-merge receipt payload is not canonical JSON".into(),
        ));
    }

    validate_receipt_semantics(&payload)?;
    Ok(payload)
}

fn validate_receipt_semantics(p: &MultiMergeReceiptPayload) -> Result<(), DomainError> {
    if p.schema_version != 1 {
        return Err(DomainError::BadRequest(format!(
            "unsupported multi-merge receipt schema_version {}",
            p.schema_version
        )));
    }
    if p.merge_version <= 0 {
        return Err(DomainError::BadRequest(
            "multi-merge receipt merge_version must be positive".into(),
        ));
    }
    if !is_lower_sha256(&p.frozen_statement_sha256) || !is_lower_sha256(&p.manifest_sha256) {
        return Err(DomainError::BadRequest(
            "multi-merge receipt hashes must be 64-char lowercase hex".into(),
        ));
    }
    if !crate::verifier::client::is_valid_verifier_identifier(&p.worker_id) {
        return Err(DomainError::BadRequest(
            "multi-merge receipt has invalid worker_id".into(),
        ));
    }
    if p.toolchain.trim().is_empty() || p.toolchain.len() > 128 {
        return Err(DomainError::BadRequest(
            "multi-merge receipt has invalid toolchain".into(),
        ));
    }
    match (p.outcome.as_str(), p.failure_class.as_deref()) {
        ("passed", None) => {
            if !are_standard_lean_axioms(&p.axioms) {
                return Err(DomainError::BadRequest(format!(
                    "passed multi-merge receipt contains non-standard axioms: {:?}",
                    p.axioms
                )));
            }
        }
        ("failed", Some("proof_rejected")) => {}
        ("infra_fault", Some("timeout" | "resource_limit" | "environment")) => {}
        _ => {
            return Err(DomainError::BadRequest(format!(
                "invalid multi-merge receipt outcome/failure_class tuple: ({:?}, {:?})",
                p.outcome, p.failure_class
            )));
        }
    }
    Ok(())
}

fn is_lower_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
