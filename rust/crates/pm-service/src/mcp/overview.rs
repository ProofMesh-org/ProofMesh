mod capacity;
#[cfg(test)]
mod tests;

use self::capacity::merge_capacity;
use super::*;

pub(super) fn compute_assemblable_nodes(
    bundle: &TaskOverviewBundle,
    shared_by_parent: &BTreeMap<&str, Vec<&str>>,
) -> BTreeSet<String> {
    let graph: Vec<_> = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .map(|n| pm_domain::assembly::AssemblyNode {
            node_id: &n.node_id,
            status: &n.status,
            parent_node_id: n.parent_node_id.as_deref(),
            depends_on: &n.depends_on,
            shared_children: shared_by_parent
                .get(n.node_id.as_str())
                .cloned()
                .unwrap_or_default(),
            has_assembly_body: n.has_assembly_body,
        })
        .collect();
    pm_domain::assembly::assemblable_set(&graph)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn single_node_solvability(
    task: &TaskSummaryRecord,
    node: &OverviewNodeRecord,
    nodes_by_id: &HashMap<&str, &OverviewNodeRecord>,
    open_leaf: bool,
    deps_ready: bool,
    evidence: &dyn ImportEvidence,
    node_failures: &[TaskFailureClassRecord],
) -> TaskSolvability {
    let mut merged_imports: BTreeSet<&str> = node.imports.iter().map(String::as_str).collect();
    for dep_id in &node.depends_on {
        if let Some(dep) = nodes_by_id.get(dep_id.as_str()) {
            merged_imports.extend(dep.imports.iter().map(String::as_str));
        }
    }

    let coverage = evidence.check(task, &merged_imports);
    let mut modules = Vec::new();
    for &name in merged_imports.iter().filter(|m| extension_module(m)) {
        let single = if coverage.environment_ready && coverage.signature_index_ready {
            coverage
        } else {
            evidence.check(task, &BTreeSet::from([name]))
        };
        modules.push(ModuleSolvability {
            name: name.to_owned(),
            mounted: coverage.environment_ready || single.environment_ready,
            signature_index_ready: coverage.signature_index_ready || single.signature_index_ready,
        });
    }

    let environment_ready = coverage.environment_ready;
    let signature_index_ready = coverage.signature_index_ready;
    let ready = open_leaf && environment_ready && signature_index_ready && deps_ready;

    let mut tags = vec![
        if ready { "solvable" } else { "not_solvable" }.to_string(),
        if environment_ready {
            "imports_ready"
        } else {
            "imports_unavailable"
        }
        .to_string(),
        if signature_index_ready {
            "signature_index_ready"
        } else {
            "signature_index_unavailable"
        }
        .to_string(),
        if deps_ready {
            "dependencies_ready"
        } else {
            "dependencies_waiting"
        }
        .to_string(),
    ];
    let history = failure_summary(node_failures);
    for cause in &history.known_missing_prerequisites {
        tags.push(cause.failure_class.clone());
    }

    let missing_modules: Vec<String> = modules
        .iter()
        .filter(|m| !m.mounted)
        .map(|m| m.name.clone())
        .collect();
    let missing_signature_indexes: Vec<String> = modules
        .iter()
        .filter(|m| !m.signature_index_ready)
        .map(|m| m.name.clone())
        .collect();

    let blockers = if ready {
        Vec::new()
    } else {
        let mut set = BTreeSet::new();
        if !deps_ready {
            set.insert("dependencies are not ready".to_string());
        }
        if !environment_ready {
            set.insert(evidence.environment_blocker(task, &merged_imports));
        }
        for m in &missing_signature_indexes {
            set.insert(format!("signature index unavailable: {m}"));
        }
        if node.status == "OPEN" && !open_leaf {
            set.insert("node is not dispatchable".to_string());
        }
        set.into_iter().collect()
    };

    TaskSolvability {
        ready,
        open_nodes: i64::from(open_leaf),
        ready_open_nodes: i64::from(ready),
        dependencies_ready: deps_ready,
        environment_ready,
        signature_index_ready,
        signature_index_revision: evidence.signature_index_revision(task).map(str::to_owned),
        modules,
        missing_modules,
        missing_signature_indexes,
        blockers: Some(blockers),
        failure_history: Some(history),
        tags,
    }
}

pub(super) struct OverviewOptions {
    pub limit: usize,
    pub offset: usize,
    pub node_id: Option<String>,
    pub include_pruned: bool,
}

impl Default for OverviewOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            node_id: None,
            include_pruned: true,
        }
    }
}

const OVERVIEW_COMPILER_SNIPPET_CHARS: usize = 300;
const OVERVIEW_MAX_COUNTEREXAMPLES_PER_NODE: usize = 5;
const OVERVIEW_MAX_PROPOSALS: usize = 20;
const OVERVIEW_PROPOSAL_BODY_PREVIEW_CHARS: usize = 1024;

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

pub(super) fn build_task_overview_payload_with_options(
    bundle: &TaskOverviewBundle,
    evidence: &dyn ImportEvidence,
    _observed_verifier_ready: bool,
    verification_job_access: &BTreeMap<String, bool>,
    now: f64,
    options: &OverviewOptions,
) -> Value {
    let nonce = generate_untrusted_nonce();
    let delimiter = format!("PM_UNTRUSTED_{nonce}");
    let t = &bundle.task;
    let check_label = if t.backend == "lean" {
        "LEAN_CHECKED"
    } else {
        "MOCK_CHECKED"
    };

    let pruned: BTreeSet<_> = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "PRUNED")
        .map(|n| n.node_id.as_str())
        .collect();
    // Keep the historical topology in the response. Only live edges take
    // part in assembly and the leaf count.
    let mut shared_by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut active_shared: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (parent, child) in &bundle.shared_edges {
        shared_by_parent.entry(parent).or_default().push(child);
        if !pruned.contains(child.as_str()) {
            active_shared.entry(parent).or_default().push(child);
        }
    }
    let assemblable = compute_assemblable_nodes(bundle, &active_shared);

    let active_parents: BTreeSet<&str> = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED")
        .filter_map(|n| n.parent_node_id.as_deref())
        .chain(active_shared.keys().copied())
        .collect();
    let ready_deps: BTreeSet<&str> = bundle
        .nodes
        .iter()
        .filter(|n| matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED"))
        .map(|n| n.node_id.as_str())
        .collect();

    let catalogue_paused = !t.dispatch_enabled && t.pause_reason.is_some();
    let task_eligible = t.status == "ACTIVE" && t.dispatch_enabled;

    let open_leaf_count = bundle
        .nodes
        .iter()
        .filter(|n| {
            task_eligible
                && n.status == "OPEN"
                && !n.dispatch_paused
                && !active_parents.contains(n.node_id.as_str())
        })
        .count() as i64;
    let leased_count = bundle.nodes.iter().filter(|n| n.status == "LEASED").count() as i64;
    let verified_leaves = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "VERIFIED" && !active_parents.contains(n.node_id.as_str()))
        .count() as i64;
    let total_leaves = bundle
        .nodes
        .iter()
        .filter(|n| n.status != "PRUNED" && !active_parents.contains(n.node_id.as_str()))
        .count() as i64;
    let needs_replan_nodes = bundle
        .nodes
        .iter()
        .filter(|n| n.status == "NEEDS_REPLAN")
        .count() as i64;
    let paused_count = bundle
        .nodes
        .iter()
        .filter(|n| {
            n.dispatch_paused && matches!(n.status.as_str(), "OPEN" | "LEASED" | "NEEDS_REPLAN")
        })
        .count() as i64;

    let summary_record = TaskSummaryRecord {
        task_id: t.task_id.clone(),
        module_name: t.module_name.clone(),
        status: t.status.clone(),
        backend: t.backend.clone(),
        owner_planner: t.owner_planner.clone(),
        co_planners: t.co_planners.clone(),
        priority: t.priority,
        tags: t.tags.clone(),
        dispatch_enabled: t.dispatch_enabled,
        pause_reason: t.pause_reason.clone(),
        open_nodes: open_leaf_count,
        leased_nodes: leased_count,
        verified_leaves,
        total_leaves,
        needs_replan_nodes,
        paused_count,
        pending_replan_proposals: bundle.pending_proposals.len() as i64,
        recent_activity_at: None,
    };
    let summary_nodes: Vec<NodeSummaryRecord> = bundle
        .nodes
        .iter()
        .map(|n| NodeSummaryRecord {
            has_active_shared_children: active_shared.contains_key(n.node_id.as_str()),
            task_id: t.task_id.clone(),
            node_id: n.node_id.clone(),
            parent_node_id: n.parent_node_id.clone(),
            statement: n.statement.clone(),
            imports: n.imports.clone(),
            depends_on: n.depends_on.clone(),
            version: n.version,
            status: n.status.clone(),
            dispatch_paused: n.dispatch_paused,
            difficulty: n.difficulty.clone(),
            min_tier: n.min_tier.clone(),
            preferred_tier: n.preferred_tier.clone(),
            claimed_by: n.claimed_by.clone(),
            model_id: n.model_id.clone(),
            model_family: n.model_family.clone(),
            harness: n.harness.clone(),
            lease_expires_at: n.lease_expires_at,
            lease_epoch: 0,
            seq: 0,
        })
        .collect();
    let task_solvability = solvability(
        &summary_record,
        &summary_nodes,
        evidence,
        Some(&bundle.failure_history),
    );

    let mut cache_by_node: BTreeMap<&str, Vec<&OverviewNegativeCacheRecord>> = BTreeMap::new();
    let mut negative_cache_by_id: HashMap<i64, &OverviewNegativeCacheRecord> = HashMap::new();
    for entry in &bundle.negative_cache {
        cache_by_node
            .entry(entry.node_id.as_str())
            .or_default()
            .push(entry);
        negative_cache_by_id.insert(entry.id, entry);
    }
    let mut failures_by_node: BTreeMap<&str, Vec<TaskFailureClassRecord>> = BTreeMap::new();
    for f in &bundle.failure_history {
        failures_by_node
            .entry(f.node_id.as_str())
            .or_default()
            .push(f.clone());
    }
    let overview_nodes_by_id: HashMap<&str, &OverviewNodeRecord> = bundle
        .nodes
        .iter()
        .map(|n| (n.node_id.as_str(), n))
        .collect();

    let nodes_total = bundle.nodes.len();
    let pruned_nodes_total = pruned.len();
    let active_nodes_total = nodes_total.saturating_sub(pruned_nodes_total);
    let filtered_nodes: Vec<&OverviewNodeRecord> = bundle
        .nodes
        .iter()
        .filter(|n| {
            if let Some(ref target) = options.node_id {
                n.node_id == *target
            } else {
                options.include_pruned || n.status != "PRUNED"
            }
        })
        .collect();
    let filtered_nodes_total = filtered_nodes.len();
    let page_slice = if options.offset >= filtered_nodes_total {
        &[][..]
    } else {
        let end = options
            .offset
            .saturating_add(options.limit.max(1))
            .min(filtered_nodes_total);
        &filtered_nodes[options.offset..end]
    };
    let has_more_nodes = options.offset.saturating_add(page_slice.len()) < filtered_nodes_total;
    let next_offset = has_more_nodes.then_some(options.offset + page_slice.len());

    let nodes_json: Vec<Value> = page_slice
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

            let raw_entries = cache_by_node
                .get(n.node_id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut count_counterexamples = Vec::new();
            let mut count_counterexamples_truncated = false;
            let mut dispositions = BTreeSet::new();
            for row in raw_entries {
                if let Some(ev) = spotlight_evidence_json(row.count_counterexample.as_deref(), &nonce) {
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
                let ev = spotlight_evidence_json(row.count_counterexample.as_deref(), &nonce);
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
                    "strategy_fingerprint": spotlight_untrusted(&fp, &nonce),
                    "member_key": spotlight_untrusted(&row.member_key, &nonce),
                    "model_family": spotlight_untrusted(&row.model_family, &nonce),
                    "count_counterexample": ev,
                    "verification_job_refs": job_refs,
                    "verification_job_refs_truncated": job_refs_truncated,
                    // negative_cache is only ever written by report_failure, so
                    // its compiler fields are member-self-reported observations,
                    // not Host-verified compiler facts: they render under
                    // [AGENT-HYPOTHESIS] and must never carry the
                    // [COMPILER-VERIFIED] label (#487 review).
                    "[AGENT-HYPOTHESIS]": {
                        "tried_approach": spotlight_untrusted(&row.tried_approach, &nonce),
                        "lean_error_digest": spotlight_untrusted(&row.lean_error_digest, &nonce),
                        "verifiable_fact": spotlight_untrusted(&row.verifiable_fact, &nonce),
                        "recommended_action": spotlight_untrusted(&row.recommended_action, &nonce),
                        "compiler_fact": spotlight_untrusted(&compiler_fact, &nonce),
                        "compiler_digest": spotlight_untrusted(&compiler_digest, &nonce),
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

            let raw_deps_ready = n.depends_on.iter().all(|d| ready_deps.contains(d.as_str()));
            let deps_ready = n.status != "PRUNED" && raw_deps_ready;
            let deps_assemblable = n.status != "PRUNED"
                && n.depends_on.iter().all(|d| assemblable.contains(d.as_str()));
            let shared_child_ids: Vec<&str> = shared_by_parent
                .get(n.node_id.as_str())
                .cloned()
                .unwrap_or_default();

            let open_leaf = task_eligible
                && n.status == "OPEN"
                && !n.dispatch_paused
                && !active_parents.contains(n.node_id.as_str());
            let node_failures = failures_by_node
                .get(n.node_id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let node_solvability = single_node_solvability(
                &summary_record,
                n,
                &overview_nodes_by_id,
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
                    json!(spotlight_untrusted(c, &nonce))
                }
            });
            let model_id_val = if n.model_id == "unknown" {
                json!(n.model_id)
            } else {
                json!(spotlight_untrusted(&n.model_id, &nonce))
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
                "hypothesis_changes": display_hypothesis_changes(n.hypothesis_changes.as_deref(), &nonce),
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
                "assemblable": assemblable.contains(&n.node_id),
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
        .collect();

    let aggregates_json: Vec<Value> = bundle
        .failure_aggregates
        .iter()
        .map(|agg| {
            json!({
                "aggregate_id": agg.aggregate_id,
                "node_version": agg.node_version,
                "failure_class": agg.failure_class,
                "prerequisite": spotlight_untrusted(&agg.prerequisite, &nonce),
                "status": agg.status,
                "failure_count": agg.failure_count,
                "streak_count": agg.streak_count,
                "member_count": agg.member_keys.len(),
                "node_ids": agg.node_ids,
                "paused_node_ids": agg.paused_node_ids,
                "pause_threshold": agg.pause_threshold,
                "last_failure_id": agg.last_failure_id,
                "created_at": agg.created_at,
                "updated_at": agg.updated_at,
                "resolved_at": agg.resolved_at,
                "resolution_reason": clean_peer_text(&agg.resolution_reason),
            })
        })
        .collect();

    let pending_proposals_total = bundle.pending_proposals.len();
    let pending_proposals_truncated = pending_proposals_total > OVERVIEW_MAX_PROPOSALS;
    let proposals_json: Vec<Value> = bundle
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
                                    Value::String(spotlight_untrusted(&bounded, &nonce)),
                                );
                            }
                        }
                        let hc_raw = obj
                            .get("hypothesis_changes")
                            .filter(|v| !v.is_null())
                            .map(|v| v.to_string());
                        child.insert(
                            "hypothesis_changes".into(),
                            display_hypothesis_changes(hc_raw.as_deref(), &nonce),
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
                "proposer_model_family": spotlight_untrusted(&p.proposer_model_family, &nonce),
                "proposer_harness": p.proposer_harness,
                "proposer_tier": p.proposer_tier,
                "status": p.status,
                "keep_children": p.keep_children,
                "shared_child_ids": p.shared_child_ids,
                "child_specs": specs,
                "glue_check": check_label,
                "glue_proof": spotlight_untrusted(&glue_proof_preview, &nonce),
                "glue_proof_bytes": p.glue_proof.len(),
                "glue_helpers": spotlight_untrusted(&glue_helpers_preview, &nonce),
                "glue_helpers_bytes": p.glue_helpers.len(),
                "rationale": spotlight_untrusted(&p.rationale, &nonce),
                "target_version": p.target_version,
                "reviewed_by": p.reviewed_by,
                "review_note": spotlight_untrusted(&p.review_note, &nonce),
                "reviewed_at": p.reviewed_at,
                "created_at": p.created_at,
                "seq": p.seq,
            })
        })
        .collect();

    let notes_json: Vec<Value> = bundle
        .recent_notes
        .iter()
        .map(|note| {
            let content = crate::workbench::spotlight_note_content(
                &note.content,
                &note.authority,
                &note.kind,
                &delimiter,
            );
            json!({
                "note_id": note.note_id,
                "task_id": note.task_id,
                "node_id": note.node_id,
                "author_member": note.author_member,
                "author_role": note.author_role,
                "kind": note.kind,
                "authority": note.authority,
                "content": content,
                "created_at": note.created_at,
            })
        })
        .collect();

    let exploration = match &bundle.exploration {
        Some(exp) => json!({
            "enabled": exp.enabled,
            "max_active": exp.max_active,
            "draft_limit": exp.draft_limit,
            "drafts_used": exp.drafts_used,
            "pending_decisions": exp.pending_decisions,
        }),
        None => json!({"enabled": false}),
    };

    let failure_history_json: Vec<Value> = bundle
        .failure_history
        .iter()
        .map(|failure| {
            let (refs, refs_truncated) = negative_cache_by_id
                .get(&failure.latest_id)
                .map(|row| verification_job_refs(row, verification_job_access))
                .unwrap_or_else(|| (Vec::new(), true));
            json!({
                "node_id": failure.node_id,
                "failure_class": failure.failure_class,
                "count": failure.count,
                "latest_id": failure.latest_id,
                "verification_job_refs": refs,
                "verification_job_refs_truncated": refs_truncated,
            })
        })
        .collect();

    let mut overview = json!({
        "task_id": t.task_id,
        "module_name": t.module_name,
        "frozen_statement": t.frozen_statement,
        "shared_prelude": t.shared_prelude,
        "status": t.status,
        "backend": t.backend,
        "merge_error": t.merge_error,
        "owner_planner": t.owner_planner,
        "co_planners": t.co_planners,
        "priority": t.priority,
        "tags": t.tags,
        "catalogue_paused": catalogue_paused,
        "dispatch_enabled": t.dispatch_enabled,
        "imports": t.imports,
        "allowed_imports": t.allowed_imports,
        "paused_count": paused_count,
        "attribution_policy": ATTRIBUTION_POLICY,
        "solvability": task_solvability,
        "solvability_tags": task_solvability.tags,
        "nodes": nodes_json,
        "nodes_total": nodes_total,
        "active_nodes_total": active_nodes_total,
        "pruned_nodes_total": pruned_nodes_total,
        "returned_nodes": page_slice.len(),
        "offset": options.offset,
        "limit": options.limit,
        "has_more": has_more_nodes,
        "next_offset": next_offset,
        "failure_aggregates": aggregates_json,
        "pending_proposals": proposals_json,
        "pending_proposals_total": pending_proposals_total,
        "pending_proposals_truncated": pending_proposals_truncated,
        "recent_notes": notes_json,
        "failure_history": failure_history_json,
        "exploration": exploration,
        "untrusted_data_delimiter": delimiter,
        "peer_policy": PEER_POLICY,
    });
    if t.backend == "lean" {
        overview["merge_capacity"] = merge_capacity(bundle, &overview_nodes_by_id, &active_shared);
    }
    overview
}
