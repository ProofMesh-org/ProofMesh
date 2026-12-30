use super::{is_valid_sha256_hex, sha256_hex, SourceDelivery, SourceRef, VerifiedSource};
use pm_domain::{is_valid_protocol_identifier, DomainError};

/// Verifies a fetched source delivery against the work item's pinned source reference.
///
/// Planning must stop when the source belongs to another project, has a mismatched
/// version, is not `accepted`, or fails content SHA-256 verification.
pub fn verify_source(
    delivery: &SourceDelivery,
    expected: &SourceRef,
) -> Result<VerifiedSource, DomainError> {
    if !is_valid_protocol_identifier(&expected.project_id)
        || !is_valid_protocol_identifier(&expected.delivery_id)
        || expected.version <= 0
    {
        return Err(DomainError::BadRequest("invalid source reference".into()));
    }
    if !is_valid_sha256_hex(&expected.expected_content_sha256) {
        return Err(DomainError::BadRequest(
            "source reference expected_content_sha256 must be 64 lowercase hex chars".into(),
        ));
    }
    if delivery.project_id != expected.project_id {
        return Err(DomainError::BadRequest(format!(
            "source project mismatch: expected {}, got {}",
            expected.project_id, delivery.project_id
        )));
    }
    if delivery.delivery_id != expected.delivery_id {
        return Err(DomainError::BadRequest(format!(
            "source delivery_id mismatch: expected {}, got {}",
            expected.delivery_id, delivery.delivery_id
        )));
    }
    if delivery.version != expected.version {
        return Err(DomainError::BadRequest(format!(
            "source version mismatch: expected {}, got {}",
            expected.version, delivery.version
        )));
    }
    if delivery.review_status != "accepted" {
        return Err(DomainError::BadRequest(format!(
            "source delivery must be accepted, got {}",
            delivery.review_status
        )));
    }
    if !is_valid_sha256_hex(&delivery.content_sha256) {
        return Err(DomainError::BadRequest(
            "source delivery content_sha256 is not valid 64-char hex".into(),
        ));
    }
    let computed = sha256_hex(delivery.content.as_bytes());
    if computed != delivery.content_sha256 {
        return Err(DomainError::BadRequest(format!(
            "source content digest mismatch: header {} != computed {}",
            delivery.content_sha256, computed
        )));
    }
    if computed != expected.expected_content_sha256 {
        return Err(DomainError::BadRequest(format!(
            "source digest does not match work reference: expected {}, got {}",
            expected.expected_content_sha256, computed
        )));
    }
    if !is_valid_protocol_identifier(&delivery.work_id) {
        return Err(DomainError::BadRequest(
            "source delivery work_id is invalid".into(),
        ));
    }
    if !is_valid_protocol_identifier(&delivery.verification_status) {
        return Err(DomainError::BadRequest(
            "source delivery verification_status is invalid".into(),
        ));
    }
    if !is_valid_protocol_identifier(&delivery.evidence_level) {
        return Err(DomainError::BadRequest(
            "source delivery evidence_level is invalid".into(),
        ));
    }
    Ok(VerifiedSource {
        project_id: delivery.project_id.clone(),
        work_id: delivery.work_id.clone(),
        delivery_id: delivery.delivery_id.clone(),
        version: delivery.version,
        evidence_level: delivery.evidence_level.clone(),
        content_sha256: computed,
    })
}
