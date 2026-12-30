use super::*;

const OVERVIEW_COMPILER_SNIPPET_CHARS: usize = 300;
const OVERVIEW_MAX_COUNTEREXAMPLES_PER_NODE: usize = 5;

pub(super) struct NodeContext<'a> {
    pub(super) shared_by_parent: &'a BTreeMap<&'a str, Vec<&'a str>>,
    pub(super) assemblable: &'a BTreeSet<String>,
    pub(super) active_parents: &'a BTreeSet<&'a str>,
    pub(super) ready_deps: &'a BTreeSet<&'a str>,
    pub(super) summary_record: &'a TaskSummaryRecord,
    pub(super) cache_by_node: &'a BTreeMap<&'a str, Vec<&'a OverviewNegativeCacheRecord>>,
    pub(super) failures_by_node: &'a BTreeMap<&'a str, Vec<TaskFailureClassRecord>>,
    pub(super) overview_nodes_by_id: &'a HashMap<&'a str, &'a OverviewNodeRecord>,
    pub(super) task_eligible: bool,
}

impl NodeContext<'_> {
    pub(super) fn render_page(
        &self,
        page_slice: &[&OverviewNodeRecord],
        evidence: &dyn ImportEvidence,
        verification_job_access: &BTreeMap<String, bool>,
        now: f64,
        nonce: &str,
        check_label: &str,
    ) -> Vec<Value> {
        page_slice
            .iter()
            .copied()
            .map(|n| {
                let leased = n.status == "LEASED";
                let replan_expires_at = if !leased {
                    n.lease_expires_at.filter(|exp| *exp > now)
                } else {
                    None
                };
                let glue_check = if n.has_glue {
                    json!(check_label)
                } else {
                    Value::Null
                };

                let raw_entries = self.cache_by_node
                    .get(n.node_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut count_counterexamples = Vec::new();
                let mut count_counterexamples_truncated = false;
                let mut dispositions = BTreeSet::new();
                for row in raw_entries {
                    if let Some(ev) = spotlight_evidence_json(row.count_counterexample.as_deref(), nonce) {
                        if let Some(disp) = ev.get("disposition").and_then(Value::as_str) {
                            dispositions.insert(disp.to_string());
                        }
                        if count_counterexamples.len() < OVERVIEW_MAX_COUNTEREXAMPLES_PER_NODE {
                            if let Some(mut obj) = ev.as_object().cloned() {
                                obj.insert("failure_id".into(), json!(row.id));
                                count_counterexamples.push(Value::Object(obj));
                            }
                        } else {
                            count_counterexamples_truncated = true;
                        }
                    }
                }

                let mut neg_entries = Vec::new();
                for row in visible_cache(raw_entries) {
                    let fp = clean_peer_text(&row.strategy_fingerprint);
                    let ev = spotlight_evidence_json(row.count_counterexample.as_deref(), nonce);
                    let (job_refs, job_refs_truncated) =
                        verification_job_refs(row, verification_job_access);
                    let compiler_fact = clip_chars(&row.compiler_fact, OVERVIEW_COMPILER_SNIPPET_CHARS);
                    let compiler_digest =
                        clip_chars(&row.compiler_digest, OVERVIEW_COMPILER_SNIPPET_CHARS);
                    neg_entries.push(json!({
                        "id": row.id,
                        "node_id": row.node_id,
                        "version": row.version,
                        "failure_class": row.failure_class,
                        "strategy_fingerprint": spotlight_untrusted(&fp, nonce),
                        "member_key": spotlight_untrusted(&row.member_key, nonce),
                        "model_family": spotlight_untrusted(&row.model_family, nonce),
                        "count_counterexample": ev,
                        "verification_job_refs": job_refs,
                        "verification_job_refs_truncated": job_refs_truncated,
                        // negative_cache is only ever written by report_failure, so
                        // its compiler fields are member-self-reported observations,
                        // not Host-verified compiler facts: they render under
                        // [AGENT-HYPOTHESIS] and must never carry the
                        // [COMPILER-VERIFIED] label (#487 review).
                        "[AGENT-HYPOTHESIS]": {
                            "tried_approach": spotlight_untrusted(&row.tried_approach, nonce),
                            "lean_error_digest": spotlight_untrusted(&row.lean_error_digest, nonce),
                            "verifiable_fact": spotlight_untrusted(&row.verifiable_fact, nonce),
                            "recommended_action": spotlight_untrusted(&row.recommended_action, nonce),
                            "compiler_fact": spotlight_untrusted(&compiler_fact, nonce),
                            "compiler_digest": spotlight_untrusted(&compiler_digest, nonce),
                        },
                    }));
                }

                let leaf_check = if n.has_glue {
                    Value::Null
                } else if n.status == "PRUNED" {
                    json!("PRUNED")
                } else if n.status == "VERIFIED" {
                    json!(check_label)
                } else if dispositions.contains("CONFIRMED") {
                    json!("COUNTEREXAMPLE_CONFIRMED")
                } else if dispositions.contains("PENDING") {
                    json!("COUNTEREXAMPLE_REPORTED")
                } else {
                    json!("UNVERIFIED")
                };

                let raw_deps_ready = n.depends_on.iter().all(|d| self.ready_deps.contains(d.as_str()));
                let deps_ready = n.status != "PRUNED" && raw_deps_ready;
                let deps_assemblable = n.status != "PRUNED"
                    && n.depends_on.iter().all(|d| self.assemblable.contains(d.as_str()));
                let shared_child_ids: Vec<&str> = self.shared_by_parent
                    .get(n.node_id.as_str())
                    .cloned()
                    .unwrap_or_default();

                let open_leaf = self.task_eligible
                    && n.status == "OPEN"
                    && !n.dispatch_paused
                    && !self.active_parents.contains(n.node_id.as_str());
                let node_failures = self.failures_by_node
                    .get(n.node_id.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let node_solvability = single_node_solvability(
                    self.summary_record,
                    n,
                    self.overview_nodes_by_id,
                    open_leaf,
                    raw_deps_ready,
                    evidence,
                    node_failures,
                );
                let node_solvability_json = json!({
                    "ready": node_solvability.ready,
                    "environment_ready": node_solvability.environment_ready,
                    "dependencies_ready": node_solvability.dependencies_ready,
                    "signature_index_ready": node_solvability.signature_index_ready,
                    "signature_index_revision": node_solvability.signature_index_revision,
                    "modules": node_solvability.modules,
                    "blockers": node_solvability.blockers.unwrap_or_default(),
                    "failure_history": node_solvability.failure_history,
                    "tags": node_solvability.tags,
                });

                let claimed_by_val = n.claimed_by.as_ref().filter(|_| leased).map(|c| {
                    if is_standard_agent_id(c) {
                        json!(c)
                    } else {
                        json!(spotlight_untrusted(c, nonce))
                    }
                });
                let model_id_val = if n.model_id == "unknown" {
                    json!(n.model_id)
                } else {
                    json!(spotlight_untrusted(&n.model_id, nonce))
                };

                let mut obj = json!({
                    "node_id": n.node_id,
                    "parent_node_id": n.parent_node_id,
                    "status": n.status,
                    "statement": n.statement,
                    "imports": n.imports,
                    "version": n.version,
                    "replan_count": n.replan_count,
                    "dispatch_paused": n.dispatch_paused,
                    "pause_reason": n.pause_reason,
                    "pause_category": n.pause_category,
                    "depends_on": n.depends_on,
                    "shared_child_ids": shared_child_ids,
                    "glue_check": glue_check,
                    "leaf_check": leaf_check,
                    "hypothesis_changes": display_hypothesis_changes(n.hypothesis_changes.as_deref(), nonce),
                    "count_counterexamples": count_counterexamples,
                    "negative_cache": neg_entries,
                    "peer_data_policy": PEER_POLICY,
                    "difficulty": n.difficulty,
                    "min_tier": n.min_tier,
                    "preferred_tier": n.preferred_tier,
                    "claimed_by": claimed_by_val,
                    "lease_expires_at": n.lease_expires_at.filter(|_| leased),
                    "contributor": n.contributor,
                    "model_id": model_id_val,
                    "model_family": n
                        .model_family
                        .as_deref()
                        .map(|v| bounds::public_claim_text(v, bounds::MAX_CLAIM_MODEL_FAMILY_BYTES)),
                    "harness": n
                        .harness
                        .as_deref()
                        .map(|v| bounds::public_claim_text(v, bounds::MAX_CLAIM_HARNESS_BYTES)),
                    "harness_version": bounds::public_claim_text(
                        &n.harness_version,
                        bounds::MAX_CLAIM_HARNESS_BYTES,
                    ),
                    "planner_guidance": n.planner_guidance,
                    "assemblable": self.assemblable.contains(&n.node_id),
                    "deps_ready": deps_ready,
                    "deps_assemblable": deps_assemblable,
                    "solvability": node_solvability_json,
                    "solvability_tags": node_solvability.tags,
                });
                if count_counterexamples_truncated {
                    obj["count_counterexamples_truncated"] = json!(true);
                }
                if let Some(exp) = replan_expires_at {
                    obj["replan_expires_at"] = json!(exp);
                }
                obj
            })
            .collect()
    }
}
