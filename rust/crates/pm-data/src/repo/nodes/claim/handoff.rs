//! Lease checkpointing, failure reporting, and idempotent submission receipts
//! (`pm-data::repo::nodes::claim::handoff`).

mod checkpoint;
mod failure;
mod receipt;

pub(crate) use checkpoint::save_checkpoint;
pub(crate) use failure::report_failure;
pub(crate) use receipt::record_or_replay_submission_receipt;

use super::super::{check_receipt_replay, effective_total_tokens, insert_receipt, ReceiptKey};
use super::extension_times;

pub(super) fn normalize_model_family(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_lowercase();
    if normalized.is_empty() || normalized == "unknown" {
        None
    } else {
        Some(normalized)
    }
}

fn effective_failure_family(requested: &str, node_family: Option<&str>) -> Option<String> {
    normalize_model_family(requested).or_else(|| node_family.and_then(normalize_model_family))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FailureTransition {
    pub next_status: &'static str,
    pub next_first_false_family: Option<String>,
    pub next_first_false_version: Option<i32>,
    pub session_outcome: &'static str,
    pub corroborated_false: bool,
    pub update_false_claim_on_keep_lease: bool,
}

pub(super) fn compute_failure_transition(
    failure_class: &str,
    release: bool,
    version: i32,
    req_model_family: &str,
    node_model_family: Option<&str>,
    existing_first_false_family: Option<&str>,
    existing_first_false_version: Option<i32>,
) -> (Option<String>, FailureTransition) {
    let effective_family = effective_failure_family(req_model_family, node_model_family);

    if failure_class != "STATEMENT_FALSE" {
        return (
            effective_family,
            FailureTransition {
                next_status: if release { "OPEN" } else { "LEASED" },
                next_first_false_family: existing_first_false_family.map(str::to_string),
                next_first_false_version: existing_first_false_version,
                session_outcome: "FAILED",
                corroborated_false: false,
                update_false_claim_on_keep_lease: false,
            },
        );
    }

    let prior_first_false = if existing_first_false_version == Some(version) {
        existing_first_false_family.and_then(normalize_model_family)
    } else {
        None
    };

    let (corroborated_false, next_first_false_family, next_first_false_version) =
        match (&prior_first_false, &effective_family) {
            (Some(prev), Some(curr)) if prev != curr => (true, Some(prev.clone()), Some(version)),
            (Some(prev), _) => (false, Some(prev.clone()), Some(version)),
            (None, Some(curr)) => (false, Some(curr.clone()), Some(version)),
            (None, None) => (false, None, None),
        };

    let next_status = if release {
        if corroborated_false {
            "NEEDS_REPLAN"
        } else {
            "OPEN"
        }
    } else {
        "LEASED"
    };

    let update_false_claim_on_keep_lease = !release
        && (next_first_false_family.as_deref() != existing_first_false_family
            || next_first_false_version != existing_first_false_version);

    (
        effective_family,
        FailureTransition {
            next_status,
            next_first_false_family,
            next_first_false_version,
            session_outcome: "FAILED_FALSE",
            corroborated_false,
            update_false_claim_on_keep_lease,
        },
    )
}
