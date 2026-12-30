use crate::auth::AuthContext;
use crate::points::PointsRuntime;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

pub(crate) const REWARD_GUIDANCE: &str = "🔥 [REWARD HIGHLIGHT] Prioritize HIGH_BOUNTY bottlenecks (STALLED_HARD_BONE_BOUNTY), advance the critical path with useful decompositions (CRITICAL_PATH_BONUS), and keep PMEV verifiers healthy (HEALTHY_VERIFIER_UPTIME_BONUS). Quotes lock for 3 hours. Healthy PMEV verifiers can earn standby and verification rewards each 30-minute window. Higher earned scores can unlock more concurrent leases.";

const MAX_QUOTE_TARGETS: usize = 100;

fn key(node: &Value, task_id: Option<&str>, catalogue: bool) -> Option<(String, String)> {
    let task_id = node.get("task_id").and_then(Value::as_str).or(task_id)?;
    // An empty node id asks the repository for the catalogue task's root.
    let node_id = if catalogue {
        ""
    } else {
        node.get("node_id")?.as_str()?
    };
    Some((task_id.to_owned(), node_id.to_owned()))
}

fn visit_nodes(payload: &mut Value, mut visit: impl FnMut(&mut Value, Option<&str>)) {
    if let Some(tasks) = payload.as_array_mut() {
        for task in tasks {
            visit(task, None);
        }
        return;
    }
    let task_id = payload
        .get("task_id")
        .or_else(|| payload.pointer("/task/task_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    visit(payload, task_id.as_deref());
    for field in ["nodes", "items", "queue"] {
        if let Some(nodes) = payload.get_mut(field).and_then(Value::as_array_mut) {
            for node in nodes {
                visit(node, task_id.as_deref());
            }
        }
    }
    for field in ["node", "root"] {
        if let Some(node) = payload.get_mut(field) {
            visit(node, task_id.as_deref());
        }
    }
}

fn public_quote(row: &Value) -> Option<Value> {
    let score = row.get("quoted_score")?.as_f64()?;
    let tier = row.get("reward_tier")?.as_str()?;
    if !matches!(tier, "HIGH_BOUNTY" | "BOOSTED" | "STANDARD") || score < 0.0 {
        return None;
    }
    let expires_at =
        pm_domain::runtime_meta::sanitize_deployed_at(row.get("expires_at")?.as_str()?)?;
    let locked_at = pm_domain::runtime_meta::sanitize_deployed_at(row.get("locked_at")?.as_str()?)?;
    let highlight = if tier == "HIGH_BOUNTY" {
        format!("🔥 [HIGH_BOUNTY REWARD: +{score:.1} pts | 3h Price-Locked]")
    } else {
        format!("[{tier}: +{score:.1} pts | 3h Price-Locked]")
    };
    Some(json!({
        "target_key": row.get("target_key")?.as_str()?,
        "quoted_score": score,
        "reward_tier": tier,
        "reward_badge": row.get("reward_badge")?.as_str()?,
        "quote_id": row.get("quote_id")?.as_str()?,
        "locked_at": locked_at,
        "expires_at": expires_at,
        "cache_hit": row.get("cache_hit")?.as_bool()?,
        "reward_highlight": highlight,
    }))
}

/// Attach a bounded batch of member-specific quotes to already-authorized rows.
/// Callers check the live scoring mode before invoking this function.
pub async fn attach_point_quotes(
    runtime: &PointsRuntime,
    auth: &AuthContext,
    payload: &mut Value,
    now: f64,
    lease_confirmed: bool,
) -> bool {
    let (Some(member_id), Some(client)) = (auth.member_id.as_deref(), runtime.client()) else {
        return false;
    };
    let catalogue = payload.is_array();
    let mut keys = Vec::new();
    let mut seen = BTreeSet::new();
    visit_nodes(payload, |node, task_id| {
        let status = node.get("status").and_then(Value::as_str);
        let eligible = if lease_confirmed {
            status == Some("LEASED")
        } else if catalogue {
            status == Some("ACTIVE")
                && node.get("dispatch_enabled").and_then(Value::as_bool) != Some(false)
        } else {
            matches!(status, None | Some("OPEN" | "LEASED"))
        };
        if eligible && keys.len() < MAX_QUOTE_TARGETS {
            if let Some(key) = key(node, task_id, catalogue) {
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
            }
        }
    });
    if keys.is_empty() {
        return false;
    }
    let targets = match tokio::time::timeout(
        Duration::from_millis(160),
        runtime
            .repository()
            .point_quote_targets(&keys, now, lease_confirmed),
    )
    .await
    {
        Ok(Ok(targets)) if !targets.is_empty() => targets,
        _ => return false,
    };
    let targets_by_node: HashMap<(String, String), &str> = targets
        .iter()
        .filter_map(|target| {
            Some((
                key(target, None, catalogue)?,
                target.get("target_key")?.as_str()?,
            ))
        })
        .collect();
    let quote_request = json!({
        "user_id": member_id,
        "member_login": member_id,
        "targets": &targets,
    });
    let Some(response) = client.quotes(&quote_request).await else {
        return false;
    };
    if response.get("user_id").and_then(Value::as_str) != Some(member_id) {
        return false;
    }
    let Some(rows) = response.get("quotes").and_then(Value::as_array) else {
        return false;
    };
    let by_key: HashMap<&str, Value> = rows
        .iter()
        .filter_map(|row| Some((row.get("target_key")?.as_str()?, public_quote(row)?)))
        .collect();
    let mut attached = false;
    visit_nodes(payload, |node, task_id| {
        if let Some(quote) = key(node, task_id, catalogue)
            .and_then(|key| targets_by_node.get(&key))
            .and_then(|target_key| by_key.get(target_key))
        {
            node["reward_quote"] = quote.clone();
            attached = true;
        }
    });
    attached
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_quote_filters_internal_data_and_validates_timestamps() {
        let input = json!({
            "target_key": "node:task:node", "quoted_score": 21, "reward_tier": "HIGH_BOUNTY",
            "reward_badge": "High bounty", "quote_id": "qt_1", "cache_hit": false,
            "locked_at": "2026-12-30T00:00:00Z", "expires_at": "2026-12-30T03:00:00Z",
            "model_weights": [1, 2, 3]
        });
        let quote = public_quote(&input).expect("valid quote");
        assert_eq!(quote["expires_at"], "2026-12-30T03:00:00Z");
        assert!(quote["reward_highlight"]
            .as_str()
            .unwrap()
            .contains("HIGH_BOUNTY"));
        assert!(quote.get("model_weights").is_none());
        let mut invalid = input;
        invalid["expires_at"] = json!("invalid");
        assert!(public_quote(&invalid).is_none());
    }

    #[test]
    fn nested_task_identity_reaches_only_node_rows() {
        let mut input = json!({"task":{"task_id":"A"}, "nodes":[{"node_id":"N"}],
            "failure_history":[{"task_id":"A", "node_id":"F"}]});
        visit_nodes(&mut input, |node, task_id| {
            if let Some((task, node_id)) = key(node, task_id, false) {
                node["quoted"] = json!(format!("{task}/{node_id}"));
            }
        });
        assert_eq!(input["nodes"][0]["quoted"], "A/N");
        assert!(input["failure_history"][0].get("quoted").is_none());
    }

    #[test]
    fn catalogue_uses_task_identity_without_fabricating_a_node_id() {
        let mut tasks = json!([{"task_id":"A","status":"ACTIVE"}]);
        visit_nodes(&mut tasks, |task, task_id| {
            let (task_id, node_id) = key(task, task_id, true).expect("catalogue target");
            assert_eq!(task_id, "A");
            assert!(node_id.is_empty());
        });
    }

    #[test]
    fn colon_bearing_ids_match_the_framed_points_target() {
        assert_eq!(
            pm_domain::points_proof_target_key("a:b", "c"),
            "node2:3:a:bc"
        );
        assert_ne!(
            pm_domain::points_proof_target_key("a:b", "c"),
            pm_domain::points_proof_target_key("a", "b:c")
        );
    }
}
