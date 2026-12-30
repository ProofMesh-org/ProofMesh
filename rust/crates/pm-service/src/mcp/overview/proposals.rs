use super::*;

pub(super) const OVERVIEW_MAX_PROPOSALS: usize = 20;
const OVERVIEW_PROPOSAL_BODY_PREVIEW_CHARS: usize = 1024;

pub(super) fn proposals_json(
    bundle: &TaskOverviewBundle,
    nonce: &str,
    check_label: &str,
) -> Vec<Value> {
    bundle
        .pending_proposals
        .iter()
        .take(OVERVIEW_MAX_PROPOSALS)
        .map(|p| {
            let specs_val = serde_json::from_str::<Value>(&p.child_specs)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
            let mut filtered_specs = Vec::new();
            if let Value::Array(arr) = specs_val {
                for spec in arr {
                    if let Value::Object(obj) = spec {
                        let mut child = Map::new();
                        for key in [
                            "node_id",
                            "depends_on",
                            "imports",
                            "difficulty",
                            "min_tier",
                            "preferred_tier",
                            "dispatch_paused",
                            "pause_category",
                        ] {
                            if let Some(v) = obj.get(key) {
                                child.insert(key.into(), v.clone());
                            }
                        }
                        child.insert("leaf_check".into(), json!("UNVERIFIED"));
                        for key in [
                            "statement",
                            "title",
                            "glue_proof",
                            "glue_helpers",
                            "note",
                            "notes",
                            "blocker_note",
                            "planner_guidance",
                            "pause_reason",
                        ] {
                            if let Some(v) = obj.get(key) {
                                let text = match v.as_str() {
                                    Some(s) => s.to_string(),
                                    None => v.to_string(),
                                };
                                let bounded = if matches!(key, "glue_proof" | "glue_helpers") {
                                    clip_chars(&text, OVERVIEW_PROPOSAL_BODY_PREVIEW_CHARS)
                                } else {
                                    text
                                };
                                child.insert(
                                    key.into(),
                                    Value::String(spotlight_untrusted(&bounded, nonce)),
                                );
                            }
                        }
                        let hc_raw = obj
                            .get("hypothesis_changes")
                            .filter(|v| !v.is_null())
                            .map(|v| v.to_string());
                        child.insert(
                            "hypothesis_changes".into(),
                            display_hypothesis_changes(hc_raw.as_deref(), nonce),
                        );
                        filtered_specs.push(Value::Object(child));
                    }
                }
            }
            let specs = Value::Array(filtered_specs);
            let glue_proof_preview =
                clip_chars(&p.glue_proof, OVERVIEW_PROPOSAL_BODY_PREVIEW_CHARS);
            let glue_helpers_preview =
                clip_chars(&p.glue_helpers, OVERVIEW_PROPOSAL_BODY_PREVIEW_CHARS);
            json!({
                "proposal_id": p.proposal_id,
                "task_id": p.task_id,
                "target_node_id": p.target_node_id,
                "proposer_member": p.proposer_member,
                "proposer_model_id": p.proposer_model_id,
                "proposer_model_family": spotlight_untrusted(&p.proposer_model_family, nonce),
                "proposer_harness": p.proposer_harness,
                "proposer_tier": p.proposer_tier,
                "status": p.status,
                "keep_children": p.keep_children,
                "shared_child_ids": p.shared_child_ids,
                "child_specs": specs,
                "glue_check": check_label,
                "glue_proof": spotlight_untrusted(&glue_proof_preview, nonce),
                "glue_proof_bytes": p.glue_proof.len(),
                "glue_helpers": spotlight_untrusted(&glue_helpers_preview, nonce),
                "glue_helpers_bytes": p.glue_helpers.len(),
                "rationale": spotlight_untrusted(&p.rationale, nonce),
                "target_version": p.target_version,
                "reviewed_by": p.reviewed_by,
                "review_note": spotlight_untrusted(&p.review_note, nonce),
                "reviewed_at": p.reviewed_at,
                "created_at": p.created_at,
                "seq": p.seq,
            })
        })
        .collect()
}
