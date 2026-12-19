//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{McpService, McpSession, NativeToolError};
use pm_data::{McpProverRepository, NodeWriteRepository};
use serde_json::{json, Value};

mod history;

const GUIDE: &str = crate::mcp::catalog::DECOMPOSITION_GUIDANCE;

pub(crate) async fn execute<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    name: &str,
    args: &Value,
    now: f64,
) -> Result<Option<Value>, NativeToolError> {
    let actor = session
        .auth
        .member_id
        .as_deref()
        .or(session.auth.agent_id.as_deref())
        .unwrap_or("anonymous");
    let result = match name {
        "get_decomposition_guide" => Some(json!({"format":"markdown","markdown":GUIDE})),
        "get_model_tiers" => {
            let model_id = args
                .get("model_id")
                .map(|id| {
                    id.as_str().ok_or_else(|| {
                        pm_domain::DomainError::BadRequest("model_id must be a string".into())
                    })
                })
                .transpose()?;
            Some(service.config.model_tiers.query(&session.auth, model_id)?)
        }
        "list_failure_history" => Some(history::list(service, session, args, now).await?),
        "list_global_notices" | "acknowledge_global_notice" => {
            let recipient = session.notice_recipient();
            if name == "acknowledge_global_notice" && recipient.is_none() {
                return Err(pm_domain::DomainError::Forbidden(
                    "a member identity is required".into(),
                )
                .into());
            }
            if name == "list_global_notices" {
                if args
                    .get("after_id")
                    .is_some_and(|v| v.as_i64().is_none_or(|id| id < 0))
                {
                    return Err((-32602, "invalid cursor".into()).into());
                }
                if args.get("unread").is_some_and(|v| !v.is_boolean()) {
                    return Err((-32602, "unread must be boolean".into()).into());
                }
            }
            Some(
                service
                    .repo
                    .prover_notice_call(name, recipient.unwrap_or_default(), args, now)
                    .await
                    .map_err(pm_data::DataError::into_domain)?,
            )
        }
        "publish_global_notice" | "revoke_global_notice" => Some(
            service
                .repo
                .prover_notice_call(name, actor, args, now)
                .await
                .map_err(pm_data::DataError::into_domain)?,
        ),
        "propose_replan" | "list_replan_proposals" | "review_replan_proposal" => Some(
            service
                .repo
                .prover_replan_call(name, actor, args, now)
                .await
                .map_err(pm_data::DataError::into_domain)?,
        ),
        _ => None,
    };
    Ok(result)
}
