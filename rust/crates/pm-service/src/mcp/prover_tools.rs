//! Native Prover read paths, broadcasts, and replan proposals.
//!
//! This module deliberately contains the MCP-shaped validation and response
//! assembly.  SQL and transaction boundaries stay in pm-data.

use super::{McpService, McpSession, NativeToolError};
use pm_data::{McpProverRepository, NodeWriteRepository};
use pm_domain::DomainError;
use serde_json::{json, Value};

mod history;
mod notices;
mod replan;

#[cfg(test)]
mod tests;

const GUIDE: &str = crate::mcp::catalog::DECOMPOSITION_GUIDANCE;

fn required_non_empty<'a>(args: &'a Value, key: &str) -> Result<&'a str, DomainError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DomainError::BadRequest(format!("{key} is required")))
}

fn optional_str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, DomainError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(DomainError::BadRequest(format!("{key} must be a string"))),
    }
}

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
                    id.as_str()
                        .ok_or_else(|| DomainError::BadRequest("model_id must be a string".into()))
                })
                .transpose()?;
            Some(service.config.model_tiers.query(&session.auth, model_id)?)
        }
        "list_failure_history" => Some(history::list(service, session, args, now).await?),
        "list_global_notices" => Some(notices::list(service, session, args, now).await?),
        "acknowledge_global_notice" => {
            Some(notices::acknowledge(service, session, args, now).await?)
        }
        "publish_global_notice" => Some(notices::publish(service, actor, args, now).await?),
        "revoke_global_notice" => Some(notices::revoke(service, actor, args, now).await?),
        "propose_replan" => Some(replan::propose(service, session, actor, args, now).await?),
        "list_replan_proposals" => Some(replan::list(service, args).await?),
        "get_verification_job" if args.get("submission_id").is_some_and(|v| !v.is_null()) => {
            Some(service.read_submission_status(session, args).await?)
        }
        _ => None,
    };
    Ok(result)
}
