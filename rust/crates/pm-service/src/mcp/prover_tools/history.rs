//! Task-scoped, opt-in reads of retained failure evidence.

use crate::mcp::{
    clean_peer_text, generate_untrusted_nonce, optional_i64, optional_present_str,
    reject_embedded_credentials, required_str, spotlight_evidence_json, spotlight_untrusted,
    validate_task_id, McpService, McpSession, NativeToolError, FAILURE_CLASSES, PEER_POLICY,
};
use pm_data::{McpProverRepository, NodeWriteRepository};
use pm_domain::{validate_entity_id, DomainError, FailureHistoryEntry, ListFailureHistoryQuery};
use serde_json::{json, Value};

const HISTORY_POLICY: &str = "Retained historical evidence only. Source signatures are not stored \
    with these records. Agent categories, fingerprints and compiler observations are self-reported. \
    Compiler rejection is not proof of mathematical falsity. Never use these records as \
    current-version votes or automatic route exclusions. Pagination is not a snapshot.";

pub(super) async fn list<R: NodeWriteRepository + McpProverRepository>(
    service: &McpService<R>,
    session: &McpSession,
    args: &Value,
    now: f64,
) -> Result<Value, NativeToolError> {
    if !matches!(
        session.auth.primary_role.as_deref(),
        Some("prover" | "planner" | "admin")
    ) {
        return Err(NativeToolError::Rpc(
            -32003,
            "participant role required".into(),
        ));
    }
    let query = history_query(args)?;
    let mut page = service
        .repo
        .list_failure_history(&query, now)
        .await
        .map_err(pm_data::DataError::into_domain)?;
    // Preserve the first native implementation's current, open-node summary.
    // Historical filters and pagination apply only to the retained entries.
    page.failures.retain(|row| {
        query.node_id.as_ref().is_none_or(|id| *id == row.node_id)
            && query
                .failure_class
                .as_ref()
                .is_none_or(|class| *class == row.failure_class)
    });
    let limit = usize::from(query.limit);
    let next_before_id = (page.entries.len() > limit).then(|| page.entries[limit - 1].record.id);
    let nonce = generate_untrusted_nonce();
    let mut entries: Vec<_> = page
        .entries
        .into_iter()
        .take(limit)
        .map(|row| history_entry(row, &nonce))
        .collect();
    service.annotate_handoffs(session, &mut entries).await;
    Ok(json!({
        "task_id":query.task_id, "entries":entries, "next_before_id":next_before_id,
        "failures":page.failures, "next_cursor":null,
        "reference_only":true, "source_signature_available":false,
        "history_policy": HISTORY_POLICY,
        "peer_policy":PEER_POLICY, "untrusted_data_delimiter":format!("PM_UNTRUSTED_{nonce}"),
    }))
}

fn history_query(args: &Value) -> Result<ListFailureHistoryQuery, NativeToolError> {
    if args.get("task_id").is_none()
        || args.as_object().is_some_and(|args| {
            args.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "task_id"
                        | "node_id"
                        | "version"
                        | "failure_class"
                        | "strategy_fingerprint"
                        | "limit"
                        | "before_id"
                )
            })
        })
    {
        return Err(NativeToolError::Rpc(
            -32602,
            "Invalid list_failure_history arguments".into(),
        ));
    }
    reject_embedded_credentials(args)?;
    let task_id = validate_task_id(required_str(args, "task_id")?)?;
    let node_id = optional_present_str(args, "node_id")?;
    if let Some(id) = node_id {
        // Match the native Planner's syntax without silently trimming an exact filter.
        if validate_entity_id("node_id", id)? != id {
            return Err(DomainError::BadRequest("invalid node_id".into()).into());
        }
    }
    let limit = match args.get("limit") {
        None => 20,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=50).contains(n))
            .ok_or_else(|| {
                DomainError::BadRequest("limit must be an integer from 1 to 50".into())
            })? as u8,
    };
    let positive = |key: &str| -> Result<_, DomainError> {
        let value = optional_i64(args, key)?;
        if value.is_some_and(|v| v < 1) {
            return Err(DomainError::BadRequest(format!(
                "{key} must be a positive integer"
            )));
        }
        Ok(value)
    };
    let failure_class = optional_present_str(args, "failure_class")?;
    if failure_class.is_some_and(|class| !FAILURE_CLASSES.contains(&class)) {
        return Err(DomainError::BadRequest("unknown failure_class".into()).into());
    }
    Ok(ListFailureHistoryQuery {
        task_id: task_id.into(),
        node_id: node_id.map(String::from),
        version: positive("version")?,
        failure_class: failure_class.map(String::from),
        strategy_fingerprint: crate::mcp::bounds::failure_fingerprint(args)?,
        limit,
        before_id: positive("before_id")?,
    })
}

fn history_entry(entry: FailureHistoryEntry, nonce: &str) -> Value {
    let row = entry.record;
    let mut truncated = Vec::new();
    let mut peer = |field: &'static str, value: &str, max: usize| {
        let mut cleaned = clean_peer_text(value);
        if let Some((end, _)) = cleaned.char_indices().nth(max) {
            cleaned.truncate(end);
            truncated.push(field);
        }
        spotlight_untrusted(&cleaned, nonce)
    };
    json!({
        "id":row.id, "node_id":row.node_id, "version":row.version,
        "current_version":entry.current_version, "is_current_version":row.version == entry.current_version,
        "failure_class":row.failure_class,
        "strategy_fingerprint":peer("strategy_fingerprint", &row.strategy_fingerprint, 96),
        "model_family":peer("model_family", &row.model_family, 160),
        "member_key":peer("member_key", &row.member_key, 160),
        // As in get_task_overview, report_failure's compiler fields are self-reported.
        "[AGENT-HYPOTHESIS]":{
            "tried_approach":peer("tried_approach", &row.tried_approach, 240),
            "lean_error_digest":peer("lean_error_digest", &row.lean_error_digest, 300),
            "verifiable_fact":peer("verifiable_fact", &row.verifiable_fact, 180),
            "recommended_action":peer("recommended_action", &row.recommended_action, 180),
            "compiler_fact":peer("compiler_fact", &row.compiler_fact, 300),
            "compiler_digest":peer("compiler_digest", &row.compiler_digest, 300),
        },
        "count_counterexample":spotlight_evidence_json(row.count_counterexample.as_deref(), nonce),
        "truncated_fields":truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::OverviewNegativeCacheRecord;

    #[test]
    fn retained_counterexample_keeps_exact_counts_and_delimits_peer_text() {
        let evidence = json!({
            "instance":"n = 2", "reproduction":"count both", "disposition":"CONFIRMED",
            "lhs_lower_bound":pm_domain::MAX_COUNT_BOUND, "rhs_upper_bound":1,
            "review_note":"checked", "reviewed_by":"reviewer"
        });
        let entry = FailureHistoryEntry {
            record: OverviewNegativeCacheRecord {
                id: 12,
                version: 3,
                count_counterexample: Some(evidence.to_string()),
                ..Default::default()
            },
            current_version: 4,
        };
        let row = history_entry(entry, "test");
        assert_eq!(row["id"], 12);
        assert_eq!(row["is_current_version"], false);
        let saved = &row["count_counterexample"];
        for key in ["lhs_lower_bound", "rhs_upper_bound", "disposition"] {
            assert_eq!(saved[key], evidence[key]);
        }
        for key in ["instance", "reproduction", "review_note", "reviewed_by"] {
            assert_eq!(
                saved[key],
                spotlight_untrusted(evidence[key].as_str().unwrap(), "test")
            );
        }
    }
}
