use super::*;
use crate::mcp::PlannerToolsBackend;

pub(crate) struct PreviewStub;

#[async_trait::async_trait]
impl PlannerToolsBackend for PreviewStub {
    async fn call(&self, _: &McpSession, _: &str, _: &Value, _: f64) -> Result<Value, DomainError> {
        Ok(json!({}))
    }

    async fn claim_candidates(
        &self,
        _: &McpSession,
        _: &crate::dispatch::DispatchQuery,
        _: f64,
        _: &crate::live::TierSnapshot,
    ) -> Result<Vec<ClaimCandidate>, DomainError> {
        Ok(vec![ClaimCandidate {
            node_id: "n-next".into(),
            version: 1,
        }])
    }
}

pub(crate) fn sample_lease(node_id: &str, now: f64) -> ClaimedNodeLease {
    ClaimedNodeLease {
        node_id: node_id.into(),
        task_id: "t1".into(),
        version: 1,
        lease_epoch: 1,
        status: "LEASED".into(),
        claimed_by: "Ada:1".into(),
        lease_expires_at: now + 1800.0,
        ..Default::default()
    }
}

pub(super) fn member_row<'a>(snap: &'a Value, member: &str) -> Option<&'a Value> {
    snap["online"]["provers"]["members"]
        .as_array()?
        .iter()
        .find(|m| m["member"].as_str() == Some(member))
}

pub(super) fn prover_state(snap: &Value, member: &str) -> Option<&'static str> {
    match member_row(snap, member).map(|m| m["state"].as_str()) {
        Some(Some("working")) => Some("working"),
        Some(Some("connected")) => Some("connected"),
        _ => None,
    }
}
