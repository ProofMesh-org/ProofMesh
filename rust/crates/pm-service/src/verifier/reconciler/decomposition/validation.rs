use pm_domain::{CommitDecompositionRequest, DecompositionVerificationContext, DomainError};
use std::collections::BTreeSet;

pub(super) fn validate_new_submission(
    req: &CommitDecompositionRequest,
    ctx: &DecompositionVerificationContext,
    now: f64,
) -> Result<(), DomainError> {
    if ctx.leaf.status != "LEASED"
        || ctx.leaf.claimed_by.as_deref() != Some(req.agent_id.as_str())
        || !ctx.leaf.lease_expires_at.is_some_and(|exp| exp > now)
    {
        return Err(DomainError::Conflict(format!(
            "stale or inactive lease for {}",
            req.operation
        )));
    }
    if let Some(expected_epoch) = req.lease_epoch {
        if expected_epoch != ctx.leaf.lease_epoch {
            return Err(DomainError::Conflict(
                "lease_epoch does not match active node lease".into(),
            ));
        }
    }
    if let Some(expected_version) = req.expected_version {
        if expected_version != ctx.leaf.node_version {
            return Err(DomainError::Conflict(
                "version does not match active node version".into(),
            ));
        }
    }
    if req.operation == "submit_skeleton" {
        let allowed_deps: BTreeSet<&str> =
            ctx.leaf.deps.iter().map(|d| d.node_id.as_str()).collect();
        for child in &req.children {
            for dep in &child.depends_on {
                if !allowed_deps.contains(dep.as_str()) {
                    return Err(DomainError::Conflict(
                        "hole_dependencies may only select the parent's declared depends_on IDs"
                            .into(),
                    ));
                }
            }
        }
    }

    // Only new submissions reach this point. Reject no-progress jobs before
    // assembling glue or reserving verifier capacity. Recheck on commit.
    for statement in req
        .children
        .iter()
        .map(|n| &n.statement)
        .chain(ctx.shared_children.iter().map(|n| &n.statement))
    {
        pm_domain::reflector::check_child(&ctx.leaf.statement, statement)
            .map_err(DomainError::BadRequest)?;
    }
    Ok(())
}
