use crate::mcp::McpSession;
use pm_domain::DomainError;
use serde_json::Value;

pub(in crate::mcp) fn reject_embedded_credentials(val: &Value) -> Result<(), DomainError> {
    match val {
        Value::String(s) => {
            if pm_domain::contains_proofmesh_secret(s) || crate::live::scrub(s, &[]) != *s {
                return Err(DomainError::BadRequest(
                    "submitted text contains a ProofMesh credential".into(),
                ));
            }
        }
        Value::Array(arr) => {
            for item in arr {
                reject_embedded_credentials(item)?;
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                reject_embedded_credentials(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(in crate::mcp) fn validate_task_id(task_id: &str) -> Result<&str, DomainError> {
    if task_id.trim().is_empty()
        || task_id.len() > 512
        || task_id.bytes().any(|b| b.is_ascii_control())
    {
        return Err(DomainError::BadRequest(
            "task_id must be 1-512 printable characters".into(),
        ));
    }
    Ok(task_id)
}

pub(in crate::mcp) fn resolve_agent_id(
    session: &McpSession,
    args: &Value,
) -> Result<String, (i64, String)> {
    if let Some(ref inst_agent) = session.auth.agent_id {
        if let Some(supplied) = args.get("agent_id") {
            let Some(supplied_str) = supplied.as_str() else {
                return Err((-32602, "agent_id must be a string".into()));
            };
            if supplied_str != inst_agent {
                return Err((
                    -32003,
                    "agent_id does not match this Prover instance".into(),
                ));
            }
        }
        return Ok(inst_agent.clone());
    }

    let agent = match args.get("agent_id") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.as_str(),
        Some(_) => return Err((-32602, "agent_id must be a string".into())),
        None => match session.auth.member_id.as_deref() {
            Some(m) => m,
            None => return Err((-32602, "agent_id is required".into())),
        },
    };
    if let Some(ref member_id) = session.auth.member_id {
        let prefix = format!("{member_id}:");
        if agent != member_id && !agent.starts_with(&prefix) {
            return Err((
                -32003,
                "agent_id does not belong to authenticated member".into(),
            ));
        }
    }
    Ok(agent.to_string())
}

pub(in crate::mcp) fn canonical_member_from_agent(agent: &str) -> String {
    agent.split(':').next().unwrap_or(agent).trim().to_string()
}
