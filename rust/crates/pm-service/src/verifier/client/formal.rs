//! Host-selected public L1 submissions. The signed request itself pins the
//! original lane signer during key rotation and late status reads.
use super::{is_valid_verifier_identifier, TrustedVerifierConfig, VerifierRequestEnvelope};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(in crate::verifier) const PREFIX: &str = "pmformal-";

pub(in crate::verifier) struct FormalDispatch {
    project_id: String,
    center_id: String,
    worker_id: String,
    reviewer_member: String,
    pub(in crate::verifier) signature_max_bytes: usize,
    required_modules: BTreeSet<String>,
    key_sha256: String,
}

impl FormalDispatch {
    pub(in crate::verifier) fn new(
        project_id: &str,
        center_id: &str,
        worker_id: &str,
        reviewer_member: &str,
        signature_max_bytes: usize,
        trusted: &TrustedVerifierConfig,
    ) -> Result<Self, String> {
        if !matches!(signature_max_bytes, 16_384 | 65_536) {
            return Err("PMEV_FORMAL_SIGNATURE_MAX_BYTES must be 16384 or 65536".into());
        }
        let key = trusted
            .pmev_receipt_keys
            .first()
            .ok_or("formal compute requires an independent PMEV L1 receipt key")?;
        if trusted.capability != "lean4:l1"
            || trusted.same_host_plans.is_some()
            || ![project_id, center_id, worker_id]
                .into_iter()
                .all(is_valid_verifier_identifier)
            || key == &trusted.receipt_key
            || trusted.fallback_receipt_keys.contains(key)
            || !super::is_valid_verifier_secret(key)
        {
            return Err("formal compute requires data-only L1, explicit identities and an independent PMEV key".into());
        }
        Ok(Self {
            project_id: project_id.to_owned(),
            center_id: center_id.to_owned(),
            worker_id: worker_id.to_owned(),
            reviewer_member: reviewer_member.to_owned(),
            signature_max_bytes,
            required_modules: trusted.required_modules.clone(),
            key_sha256: hex::encode(Sha256::digest(key.as_bytes())),
        })
    }

    pub(in crate::verifier) fn accepts(
        &self,
        imports: &BTreeSet<String>,
        authenticated: Option<&str>,
    ) -> bool {
        self.required_modules.is_disjoint(imports)
            && !authenticated
                .is_some_and(|member| member.eq_ignore_ascii_case(&self.reviewer_member))
    }

    pub(in crate::verifier) fn mark(
        &self,
        request: &mut VerifierRequestEnvelope,
        payload: &mut Value,
        submitter: &str,
    ) {
        if request.project_id == self.project_id
            && request.capability == "lean4:l1"
            && (1..=64).contains(&submitter.len())
            && submitter.bytes().all(|b| b.is_ascii_graphic())
            && !submitter.eq_ignore_ascii_case(&self.reviewer_member)
        {
            request.request_id =
                request_id(&request.delivery_id, &self.worker_id, &self.key_sha256);
            payload["formal_compute"] = json!({
                "center_id": self.center_id, "worker_id": self.worker_id,
                "key_sha256": self.key_sha256
            });
        }
    }
}

// delivery_id is the unique, Host-generated job ID. Do not put the raw key or
// even a reusable key fingerprint on the wire.
fn request_id(delivery_id: &str, worker: &str, key_sha256: &str) -> String {
    let binding = format!("pmev-formal-v1\n{delivery_id}\n{worker}\n{key_sha256}");
    format!(
        "{PREFIX}{}",
        hex::encode(Sha256::digest(binding.as_bytes()))
    )
}

pub(super) fn matches_signer(
    request: &VerifierRequestEnvelope,
    receipt: &Value,
    key: &str,
) -> bool {
    let Some(worker) = receipt["worker_id"]
        .as_str()
        .filter(|w| is_valid_verifier_identifier(w))
    else {
        return false;
    };
    request.capability == "lean4:l1"
        && request.request_id
            == request_id(
                &request.delivery_id,
                worker,
                &hex::encode(Sha256::digest(key.as_bytes())),
            )
}

pub(super) fn valid_decision(receipt: &Value) -> bool {
    // The first line is protocol data. Diagnostic text may follow on failure.
    let Some(id) = receipt["detail"]
        .as_str()
        .and_then(|detail| detail.split('\n').next())
        .and_then(|line| line.strip_prefix("pmev-decision-v1 "))
    else {
        return false;
    };
    receipt
        .as_object()
        .is_some_and(|obj| obj.len() == 19 && obj.contains_key("failure_class"))
        && receipt["trusted"] == true
        && matches!(receipt["outcome"].as_str(), Some("passed" | "failed"))
        && id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        })
}
