//! Host policy for the opt-in PMEV computation lane. The authenticated
//! coordinator can request a permit, but only the database can award a lease.

use crate::account::sha256_hex;
use async_trait::async_trait;
use pm_data::{DataError, FormalComputeRepository};
use pm_domain::{
    is_valid_protocol_identifier, validate_member_id, DomainError, FormalDecision,
    FormalDecisionRequest, FormalPermit, FormalPermitRequest,
};
use std::sync::Arc;

#[derive(Clone, PartialEq, Eq)]
pub struct FormalComputeConfig {
    pub center_id: String,
    /// Canonical receipt signer. This is separate from the rerun device.
    pub worker_id: String,
    pub project_id: String,
    /// Maximum UTF-8 bytes in a declaration sent to the formal pilot.
    pub signature_max_bytes: usize,
    pub reviewer_member: String,
    pub reviewer_worker: String,
}

#[async_trait]
pub trait FormalComputeApi: Send + Sync {
    async fn permit(
        &self,
        pat: &str,
        request: FormalPermitRequest,
    ) -> Result<FormalPermit, DomainError>;
    async fn decide(&self, request: FormalDecisionRequest) -> Result<FormalDecision, DomainError>;
}

pub struct FormalComputeService {
    repo: Arc<dyn FormalComputeRepository>,
    config: FormalComputeConfig,
}

impl FormalComputeService {
    pub fn new(repo: Arc<dyn FormalComputeRepository>, config: FormalComputeConfig) -> Self {
        Self { repo, config }
    }

    fn is_reviewer_member(&self, member: &str) -> bool {
        self.config.reviewer_member.eq_ignore_ascii_case(member)
    }
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_device_id(s: &str) -> bool {
    s.strip_prefix("draft-").is_some_and(|id| lower_hex(id, 12))
}

fn valid_member(s: &str) -> bool {
    s.trim() == s && validate_member_id(s).is_ok()
}

fn storage_error(err: DataError) -> DomainError {
    match err {
        DataError::Conflict(_) => DomainError::Conflict("formal_compute_conflict".into()),
        DataError::Forbidden(_) => DomainError::Forbidden("formal_compute_denied".into()),
        _ => DomainError::ServiceUnavailable("formal_compute_unavailable".into()),
    }
}

#[async_trait]
impl FormalComputeApi for FormalComputeService {
    async fn permit(
        &self,
        pat: &str,
        mut request: FormalPermitRequest,
    ) -> Result<FormalPermit, DomainError> {
        if !pat.starts_with("pmt_")
            || !(5..=512).contains(&pat.len())
            || !pat.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(DomainError::Unauthorized("invalid_worker_token".into()));
        }
        if !valid_member(&request.member_id) || !lower_hex(&request.scope, 64) {
            return Err(DomainError::BadRequest("invalid_formal_permit".into()));
        }
        request.token_hash = sha256_hex(pat);
        if request.worker_id != format!("draft-{}", &request.token_hash[..12])
            || self.is_reviewer_member(&request.member_id)
            || request.worker_id == self.config.reviewer_worker
        {
            return Err(DomainError::Forbidden("formal_compute_denied".into()));
        }
        request.center_id.clone_from(&self.config.center_id);
        self.repo
            .formal_permit(&request)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| DomainError::Forbidden("formal_compute_denied".into()))
    }

    async fn decide(
        &self,
        mut request: FormalDecisionRequest,
    ) -> Result<FormalDecision, DomainError> {
        let valid_evidence = match request.certificate_sha256.as_deref() {
            Some(digest) => request.passed && lower_hex(digest, 64),
            None => !request.passed,
        };
        if !request.request_id.starts_with("pmformal-")
            || !is_valid_protocol_identifier(&request.request_id)
            || !lower_hex(&request.request_sha256, 64)
            || !lower_hex(&request.scope, 64)
            || !valid_member(&request.member_id)
            || !is_device_id(&request.worker_id)
            || !request
                .lease_id
                .strip_prefix("lease-")
                .is_some_and(|id| lower_hex(id, 16) && id != "0000000000000000")
            || request.lease_epoch <= 0
            || !(1..=i64::from(u32::MAX)).contains(&request.attempt)
            || !valid_evidence
        {
            return Err(DomainError::BadRequest("invalid_formal_decision".into()));
        }
        let reviewer = self.is_reviewer_member(&request.member_id);
        let reviewer_device = request.worker_id == self.config.reviewer_worker;
        request.executor_allowed = match request.permit_id.as_deref() {
            Some(id)
                if is_valid_protocol_identifier(id) && request.generation > 0 && request.passed =>
            {
                !reviewer && !reviewer_device
            }
            None if request.generation == 0 => reviewer && reviewer_device,
            _ => return Err(DomainError::Forbidden("invalid_formal_executor".into())),
        };
        request.center_id.clone_from(&self.config.center_id);
        // This is the first database call: the transaction can return an
        // already committed decision even when authorization has since changed.
        self.repo
            .formal_decide(&request)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| DomainError::Conflict("formal_decision_unconfirmed".into()))
    }
}
