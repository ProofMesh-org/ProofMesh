use super::{optional_str_arg, required_non_empty, McpService, McpSession, NativeToolError};
use pm_data::{DataError, McpProverRepository, NodeWriteRepository};
use pm_domain::{contains_proofmesh_secret, DomainError, NoticeFeedQuery, PublishNoticeDbParams};
use serde_json::{json, Value};

pub(super) fn parse_publish_notice_params(
    actor: &str,
    args: &Value,
    now: f64,
) -> Result<PublishNoticeDbParams, DomainError> {
    let request_key = required_non_empty(args, "request_key")?.trim();
    if request_key.chars().count() > 128 {
        return Err(DomainError::BadRequest(
            "expected request_key of 1-128 characters".into(),
        ));
    }
    let body = required_non_empty(args, "body")?.trim();
    if body.chars().count() > 4096 {
        return Err(DomainError::BadRequest(
            "expected notice text of 1-4096 characters".into(),
        ));
    }
    let audience = optional_str_arg(args, "audience")?.unwrap_or("agent");
    if !matches!(audience, "human" | "agent") {
        return Err(DomainError::BadRequest(
            "audience must be human or agent".into(),
        ));
    }
    let level = optional_str_arg(args, "level")?.unwrap_or("info");
    if !matches!(level, "info" | "warning" | "critical") {
        return Err(DomainError::BadRequest(
            "level must be info, warning, or critical".into(),
        ));
    }
    let action = optional_str_arg(args, "action")?.unwrap_or("inform");
    if !matches!(action, "inform" | "normal" | "pause" | "focus")
        || (action != "inform" && audience != "agent")
    {
        return Err(DomainError::BadRequest("invalid scheduling action".into()));
    }
    let public = match args.get("public") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            return Err(DomainError::BadRequest("public must be a boolean".into()));
        }
    };
    if public && audience != "human" {
        return Err(DomainError::BadRequest(
            "public notices must target human audience".into(),
        ));
    }
    let task_id = optional_str_arg(args, "task_id")?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if task_id.is_some() != (action == "focus") {
        return Err(DomainError::BadRequest(
            "focus requires a target task".into(),
        ));
    }
    if [request_key, body]
        .into_iter()
        .chain(task_id)
        .any(contains_proofmesh_secret)
    {
        return Err(DomainError::BadRequest(
            "submitted data contains a ProofMesh credential".into(),
        ));
    }
    let opt_ts = |key: &str| -> Result<Option<f64>, DomainError> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_f64()
                .filter(|n| n.is_finite() && (-1e15..1e15).contains(n))
                .map(Some)
                .ok_or_else(|| {
                    DomainError::BadRequest(format!("{key} must be a finite Unix time"))
                }),
        }
    };
    Ok(PublishNoticeDbParams {
        publisher: actor.to_string(),
        request_key: request_key.to_string(),
        audience: audience.to_string(),
        body: body.to_string(),
        level: level.to_string(),
        public,
        action: action.to_string(),
        task_id: task_id.map(str::to_string),
        starts_at: opt_ts("starts_at")?,
        expires_at: opt_ts("expires_at")?,
        deadline: opt_ts("deadline")?,
        now,
    })
}

fn require_positive_notice_id(args: &Value) -> Result<i64, DomainError> {
    args.get("notice_id")
        .and_then(Value::as_i64)
        .filter(|id| *id >= 1)
        .ok_or_else(|| DomainError::BadRequest("notice_id must be a positive integer".into()))
}

fn notice_wire_json(n: &pm_domain::SiteNoticeRecord) -> Value {
    json!({
        "id": n.id,
        "body": n.body,
        "level": n.level,
        "action": n.action,
        "task_id": n.task_id,
        "starts_at": n.starts_at,
        "expires_at": n.expires_at,
        "deadline": n.deadline,
    })
}

pub(super) async fn list<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
    let recipient = session.notice_recipient();
    let after_id = match args.get("after_id") {
        None => 0,
        Some(v) => v
            .as_i64()
            .filter(|id| *id >= 0)
            .ok_or_else(|| NativeToolError::from((-32602, "invalid cursor".into())))?,
    };
    let unread_only = match args.get("unread") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| NativeToolError::from((-32602, "unread must be boolean".into())))?,
    };
    let query = NoticeFeedQuery {
        audience: "agent".into(),
        after_id,
        latest: false,
        public_only: false,
        unread_only,
        member: recipient.filter(|s| !s.is_empty()).map(str::to_owned),
        record_delivery: true,
    };
    let (rows, schedule) = service
        .repo
        .list_agent_notices(&query, now)
        .await
        .map_err(DataError::into_domain)?;
    let cursor = rows.last().map_or(after_id, |row| row.id);
    let notices: Vec<_> = rows.iter().map(notice_wire_json).collect();
    Ok(json!({
        "notices": notices,
        "next_cursor": cursor,
        "schedule": schedule,
    }))
}

pub(super) async fn acknowledge<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
    let Some(recipient) = session.notice_recipient() else {
        return Err(DomainError::Forbidden("a member identity is required".into()).into());
    };
    let id = require_positive_notice_id(args)?;
    service
        .repo
        .acknowledge_global_notice(id, recipient, now)
        .await
        .map_err(DataError::into_domain)?;
    Ok(json!({"acknowledged": id}))
}

pub(super) async fn publish<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    actor: &str,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
    let params = parse_publish_notice_params(actor, args, now)?;
    let notice = service
        .repo
        .publish_global_notice(&params)
        .await
        .map_err(|e| match e {
            DataError::Conflict(msg) if msg == "invalid notice time window" => {
                DomainError::BadRequest(msg)
            }
            other => other.into_domain(),
        })?;
    Ok(notice_wire_json(&notice))
}

pub(super) async fn revoke<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    actor: &str,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
    let id = require_positive_notice_id(args)?;
    service
        .repo
        .revoke_global_notice(id, actor, now)
        .await
        .map_err(DataError::into_domain)?;
    Ok(json!({"revoked": id}))
}
