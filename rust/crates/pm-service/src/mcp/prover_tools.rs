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
        "search_success_cases" => Some(search_success_cases(service, args)?),
        _ => None,
    };
    Ok(result)
}

/// Read-only success-proof-case search (`search_success_cases`).
///
/// The indexed corpus is static Rust data loaded by `pm-service`; this tool never
/// writes tasks, leases, failures, notes, or tool packages.
fn search_success_cases<R>(
    service: &McpService<R>,
    args: &Value,
) -> Result<Value, pm_domain::DomainError> {
    use pm_domain::DomainError;

    super::reject_embedded_credentials(args)?;
    let query = match args.get("query") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(DomainError::BadRequest("query must be a string".into())),
    };
    let techniques = match args.get("techniques") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out: Vec<String> = Vec::new();
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(DomainError::BadRequest(
                        "techniques must be an array of strings".into(),
                    ));
                };
                if !out.iter().any(|existing| existing == name) {
                    out.push(name.to_string());
                }
            }
            out
        }
        Some(_) => {
            return Err(DomainError::BadRequest(
                "techniques must be an array of strings".into(),
            ))
        }
    };
    let exclude_grh = super::optional_bool(args, "exclude_grh")?.unwrap_or(false);
    let proof_role = super::optional_nonempty_str(args, "proof_role")?.map(str::to_string);
    let target_profile = super::optional_nonempty_str(args, "target_profile")?.map(str::to_string);
    let limit_raw = super::optional_i64(args, "limit")?
        .unwrap_or(pm_success_miner::SEARCH_LIMIT_DEFAULT as i64);
    if !(1..=pm_success_miner::SEARCH_LIMIT_MAX as i64).contains(&limit_raw) {
        return Err(DomainError::BadRequest(format!(
            "limit must be an integer from 1 to {}",
            pm_success_miner::SEARCH_LIMIT_MAX
        )));
    }
    let offset_raw = super::optional_i64(args, "offset")?.unwrap_or(0);
    if offset_raw < 0 {
        return Err(DomainError::BadRequest(
            "offset must be a nonnegative 63-bit integer".into(),
        ));
    }
    let request = pm_success_miner::SearchRequest {
        query,
        techniques,
        exclude_grh,
        proof_role,
        target_profile,
        limit: limit_raw as usize,
        offset: offset_raw as usize,
    };
    let corpus = &service.config.success_cases;
    let response = corpus
        .index
        .search(&request)
        .map_err(DomainError::BadRequest)?;
    let mut payload = serde_json::to_value(&response)
        .map_err(|e| DomainError::Internal(format!("encode success case search: {e}")))?;
    let corpus_stats = serde_json::to_value(&corpus.index.corpus)
        .map_err(|e| DomainError::Internal(format!("encode corpus stats: {e}")))?;
    let assumptions = serde_json::to_value(&corpus.index.assumptions)
        .map_err(|e| DomainError::Internal(format!("encode assumption stats: {e}")))?;
    let obj = payload
        .as_object_mut()
        .ok_or_else(|| DomainError::Internal("success case payload is not an object".into()))?;
    obj.insert("available".into(), json!(true));
    obj.insert("read_only".into(), json!(true));
    obj.insert("index_source".into(), json!(corpus.source));
    obj.insert(
        "using_builtin_fixture".into(),
        json!(corpus.source == "builtin_fixture"),
    );
    obj.insert("load_warning".into(), json!(corpus.warning));
    obj.insert("index_sha256".into(), json!(corpus.index.canonical_sha256));
    obj.insert("schema_version".into(), json!(corpus.index.schema_version));
    obj.insert("generator".into(), json!(corpus.index.generator));
    obj.insert(
        "generator_version".into(),
        json!(corpus.index.generator_version),
    );
    obj.insert("corpus".into(), corpus_stats);
    obj.insert("assumptions".into(), assumptions);
    obj.insert("policy".into(), json!(pm_success_miner::SEARCH_POLICY));
    let hint = if corpus.source == "builtin_fixture" {
        "Built-in curated fixture index. Set PM_SUCCESS_CORPUS_INDEX to a full index built with `pm-success-miner index` to search the complete corpus."
    } else {
        "Index loaded from PM_SUCCESS_CORPUS_INDEX. Cases are static reference evidence; verify any transfer in Lean before use."
    };
    obj.insert("hint".into(), json!(hint));
    Ok(payload)
}
