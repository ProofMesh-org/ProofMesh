//! Replanning mutations hold node locks in order before locking the task.
pub(crate) mod apply;
pub(crate) mod child_specs;
mod counterexample;
pub(crate) mod dag;
pub(crate) mod proposals;
mod reset;
pub(crate) mod validation;
pub(crate) mod verified;

pub(super) use counterexample::review_count_counterexample;
pub(super) use reset::replan_node;

use super::*;
use crate::repo::nodes::{check_receipt_replay, insert_receipt, ReceiptKey};

fn ensure_task_not_archived(status: &str) -> Result<(), DomainError> {
    if status == "ARCHIVED" {
        return Err(DomainError::Conflict(
            "cannot replan an archived task".into(),
        ));
    }
    Ok(())
}

// Bare resets and structured writes share one scope. Reusing an ID across
// modes must conflict, even if the planner reconnects or a worker claims it.
fn replan_receipt_key<'a>(
    actor: &'a PlannerActor,
    node_id: &'a str,
    operation_id: &'a str,
) -> ReceiptKey<'a> {
    ReceiptKey {
        operation: "replan_node",
        member_id: actor.member_id.as_deref().unwrap_or_default(),
        agent_id: if actor.member_id.is_some() {
            "member"
        } else {
            "host"
        },
        node_id,
        lease_epoch: 0,
        submission_id: operation_id,
    }
}

async fn replay_receipt<T: serde::de::DeserializeOwned>(
    db: &mut sqlx::PgConnection,
    key: &ReceiptKey<'_>,
    digest: &str,
) -> Result<Option<T>, DomainError> {
    check_receipt_replay(db, key, digest)
        .await
        .map_err(|err| match err {
            DataError::Conflict(_) => DomainError::Conflict(
                "operation_id already used with a different request digest".into(),
            ),
            other => other.into_domain(),
        })?
        .map(|raw| {
            serde_json::from_str(&raw)
                .map_err(|e| DomainError::Internal(format!("invalid replan receipt: {e}")))
        })
        .transpose()
}
