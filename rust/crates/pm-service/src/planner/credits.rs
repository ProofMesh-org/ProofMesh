use pm_data::{DataError, TaskRepository};
use pm_domain::DomainError;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Generic task credits view (`GET /api/tasks/{task_id}/credits` and MCP `get_task_credits`):
/// per-member attribution rows, primary model/harness selection, and attribution Markdown.
pub async fn task_credits<R: TaskRepository>(
    repo: &R,
    task_id: &str,
) -> Result<Value, DomainError> {
    if !repo
        .task_exists(task_id)
        .await
        .map_err(DataError::into_domain)?
    {
        return Err(DomainError::NotFound(format!("task {task_id}")));
    }
    let rows = repo
        .task_credit_rows(task_id)
        .await
        .map_err(DataError::into_domain)?;
    let contributors: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "contributor": row.contributor,
                "model_id": row.model_id,
                "model_family": row.model_family,
                "harness": row.harness,
                "harness_version": row.harness_version,
                "verified_leaves": row.verified_leaves,
                "decompositions": row.decompositions,
            })
        })
        .collect();
    let mut models: BTreeMap<&str, i64> = BTreeMap::new();
    let mut harnesses: BTreeMap<&str, i64> = BTreeMap::new();
    let mut lines: Vec<String> = Vec::new();
    for row in &rows {
        let count = row.verified_leaves + row.decompositions;
        *models.entry(row.model_id.as_str()).or_default() += count;
        *harnesses.entry(row.harness.as_str()).or_default() += count;
        let line = format!(
            "{} | {} ({}) | {} {} | {} verified leaves, {} decompositions",
            row.contributor,
            row.model_id,
            row.model_family,
            row.harness,
            row.harness_version.as_deref().unwrap_or("None"),
            row.verified_leaves,
            row.decompositions,
        );
        lines.push(format!(
            "    {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&line))
        ));
    }
    let model = primary_of(&models);
    let harness = primary_of(&harnesses);
    let mut markdown = vec![
        "### ProofMesh attribution".to_string(),
        String::new(),
        format!(
            "    Primary model: {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&model))
        ),
        format!(
            "    Primary harness: {}",
            collapse_whitespace(&pm_domain::clean_peer_text(&harness))
        ),
        String::new(),
    ];
    if lines.is_empty() {
        markdown.push("No credited contributions yet.".to_string());
    } else {
        markdown.extend(lines);
    }
    Ok(json!({
        "primary_model": model,
        "primary_harness": harness,
        "contributors": contributors,
        "attribution_markdown": markdown.join("\n"),
    }))
}

fn primary_of(counts: &BTreeMap<&str, i64>) -> String {
    counts
        .iter()
        .min_by(|(name_a, count_a), (name_b, count_b)| {
            count_b.cmp(count_a).then_with(|| name_a.cmp(name_b))
        })
        .map(|(name, _)| name.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
