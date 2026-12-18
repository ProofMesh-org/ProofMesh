//! MCP discovery contracts. Keep the description, required keys and properties
//! together. Never advertise an unknown tool as a zero-argument function.

use super::catalog::{McpRoutingPolicy, McpToolRoute, FAILURE_CLASSES, NOTE_KINDS};
use super::promotion_gate::{PARITY_CLASSES, REPRESENTATION_KINDS, SHIFT_REGIMES};
use super::signatures::{DEFAULT_RESULTS, MAX_QUERY_BYTES, MAX_RESULTS};
use super::skeleton::{MAX_PROOF_BYTES, MAX_SKELETON_BYTES};
use super::{McpSession, MAX_COMPILER_OBSERVATION_BYTES, MAX_TOKEN_COUNT};
use pm_domain::{DISPATCH_PAUSE_CATEGORIES, MODEL_TIERS, NODE_DIFFICULTIES};
use serde_json::{json, Value};

mod research;
pub use research::complete_research_catalog;

type Contract = (&'static str, &'static [&'static str], Value);

fn nonempty() -> Value {
    json!({"type":"string","minLength":1,"pattern":r"\S"})
}

fn bounded(max: usize) -> Value {
    json!({"type":"string","minLength":1,"pattern":r"\S","maxLength":max})
}

fn positive_id() -> Value {
    json!({"type":"integer","minimum":1,"maximum":i64::MAX})
}

fn strings() -> Value {
    json!({"type":"array","items":nonempty()})
}

fn module_name() -> Value {
    json!({"type":"string","minLength":1,"maxLength":256,
           "pattern":r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)*$"})
}

fn modules() -> Value {
    json!({"type":"array","items":module_name()})
}

fn model_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":96,
           "pattern":"^[A-Za-z0-9][A-Za-z0-9 ._:/+-]*$"})
}

fn entity_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":128,
           "pattern":"^[A-Za-z0-9][A-Za-z0-9._:-]*$"})
}

fn member_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":32,
           "pattern":"^[A-Za-z0-9][A-Za-z0-9._-]*$"})
}

fn clearable_tier() -> Value {
    let mut tiers = MODEL_TIERS.to_vec();
    tiers.push("");
    json!({"type":"string","enum":tiers})
}

fn family_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":128,
           "pattern":"^[A-Za-z0-9][A-Za-z0-9._-]*$"})
}

fn proof() -> Value {
    bounded(MAX_PROOF_BYTES)
}

fn helpers() -> Value {
    json!({"type":"string","maxLength":MAX_PROOF_BYTES})
}

fn epoch() -> Value {
    json!({"type":"integer","minimum":1,"maximum":i32::MAX})
}

fn submission_id() -> Value {
    json!({"type":"string","pattern":"^[A-Za-z0-9_.-]{1,96}$",
           "description":"Supply with the claim's lease_epoch. Reuse the same ID and arguments on retry."})
}

fn hypothesis_changes() -> Value {
    json!({"type":"array","maxItems":8,"items":{
        "type":"object","required":["kind"],"properties":{
            "kind":{"type":"string","enum":["added","removed","weakened"]},
            "before":{"type":"string","maxLength":512},
            "after":{"type":"string","maxLength":512},
            "generalization_reason":{"type":"string","maxLength":512}
        }
    }})
}

// Proposal and exploration children use the same wire format. The opt-in
// native refinement parser reads hypothesis_changes as a list of strings.
fn child_spec() -> Value {
    json!({"type":"object","required":["node_id","statement"],"properties":{
        "node_id":nonempty(), "statement":nonempty(),
        "difficulty":{"type":"string","enum":NODE_DIFFICULTIES,"default":"normal"},
        "min_tier":{"type":"string","enum":MODEL_TIERS},
        "preferred_tier":{"type":"string","enum":MODEL_TIERS},
        "imports":modules(), "depends_on":strings(),
        "hypothesis_changes":hypothesis_changes(),
    }})
}

fn planner_child_spec() -> Value {
    let mut child = child_spec();
    let props = &mut child["properties"];
    props["planner_guidance"] = json!({"type":"string","maxLength":4096});
    props["dispatch_paused"] = json!({"type":"boolean"});
    props["pause_category"] = json!({"type":"string","enum":DISPATCH_PAUSE_CATEGORIES});
    props["pause_reason"] = json!({"type":"string","maxLength":512});
    child
}

fn retained_ids() -> Value {
    json!({"type":"array","maxItems":8,"items":nonempty()})
}

fn promotion_candidate() -> Value {
    let digest = json!({"type":"string","pattern":"^[0-9a-f]{64}$"});
    json!({
        "type":"object",
        "required":["candidate_id","family_id","parity_class","source_sha256",
                    "config_sha256","report_sha256","missing_inputs"],
        "properties":{
            "candidate_id":nonempty(), "family_id":family_id(),
            "parity_class":{"type":"string","enum":PARITY_CLASSES},
            "shift_regime":{"type":"string","enum":SHIFT_REGIMES},
            "representation_kind":{"type":"string","enum":REPRESENTATION_KINDS},
            "source_sha256":digest, "config_sha256":digest, "report_sha256":digest,
            "lean_reduction_skeleton":nonempty(), "route_description":nonempty(),
            "missing_inputs":{"type":"array","items":{
                "type":"object","required":["text","tier","isolated"],"properties":{
                    "text":nonempty(),
                    "tier":{"type":"string","enum":[
                        "R0_classical_established","R1_known_local_reduction",
                        "R2_open_or_unproved_conjecture","insufficient_evidence",
                        "R0ClassicalEstablished","R1KnownLocalReduction",
                        "R2OpenOrUnprovedConjecture","InsufficientEvidence"
                    ]},
                    "isolated":{"type":"boolean"}
                }
            }}
        }
    })
}

pub(super) fn definition(name: &str, session: &McpSession, routing: &McpRoutingPolicy) -> Value {
    let upstream = routing.route(name) == McpToolRoute::FallbackPython;
    let (description, required, mut properties) = contract(name, upstream);
    let mut required = required.to_vec();

    // resolve_agent_id supplies the authenticated identity. A host session
    // without either identity has to supply its own agent or member ID.
    if session.auth.agent_id.is_none()
        && properties.get("agent_id").is_some()
        && !required.contains(&"agent_id")
        && name != "get_lease_status"
        && (session.auth.member_id.is_none()
            || (upstream && matches!(name, "submit_skeleton" | "submit_refinement")))
    {
        required.push("agent_id");
    }
    if name == "list_active_leases" && session.auth.member_id.is_none() {
        required.push("member_id");
    }
    if matches!(
        name,
        "save_checkpoint"
            | "report_failure"
            | "submit_proof"
            | "submit_skeleton"
            | "submit_refinement"
    ) {
        for key in ["tokens_used", "input_tokens", "output_tokens"] {
            properties[key] = json!({"type":"integer","minimum":0,"maximum":MAX_TOKEN_COUNT});
        }
        properties["tokens_used"]["description"] =
            json!("Must cover input_tokens plus output_tokens.");
    }

    let mut schema = json!({"type":"object","properties":properties,"required":required});
    if session.research_work_id.is_some() || session.handoff_only {
        research::scope_schema(name, &mut schema, session.handoff_only);
    }
    // A root anyOf next to type/properties fails strict Gemini adapters.
    // Document the alternatives on the tool, keeping each property singly typed.
    if matches!(name, "check_route_barriers" | "validate_parity_promotion") {
        schema["minProperties"] = json!(1);
    }
    json!({"name":name,"description":description,"inputSchema":schema})
}

fn contract(name: &str, upstream: bool) -> Contract {
    match name {
        "get_decomposition_guide" => (
            "Read the guidance for choosing and checking a proof decomposition.",
            &[], json!({}),
        ),
        "get_model_tiers" => (
            "List effective model tiers and optionally classify a model for this member.",
            &[], json!({"model_id":model_id()}),
        ),
        "list_global_notices" => (
            "Page through agent notices after a notice ID.",
            &[], json!({"after_id":{"type":"integer","minimum":0,"default":0},"unread":{"type":"boolean"}}),
        ),
        "acknowledge_global_notice" => (
            "Acknowledge a notice delivered to the current recipient.",
            &["notice_id"], json!({"notice_id":positive_id()}),
        ),
        "publish_global_notice" => (
            "Publish a global notice or a scheduling action for the specified audience.",
            &["request_key","body"], json!({
                "request_key":bounded(128), "body":bounded(4096),
                "audience":{"type":"string","enum":["human","agent"],"default":"agent"},
                "level":{"type":"string","enum":["info","warning","critical"],"default":"info"},
                "public":{"type":"boolean","default":false},
                "action":{"type":"string","enum":["inform","normal","pause","focus"],"default":"inform"},
                "task_id":nonempty(), "starts_at":{"type":"number"},
                "expires_at":{"type":"number"}, "deadline":{"type":"number"},
            }),
        ),
        "revoke_global_notice" => (
            "Revoke a global notice by ID.",
            &["notice_id"], json!({"notice_id":positive_id()}),
        ),
        "propose_replan" => (
            "Submit replacement glue and a rationale for planner review. Supply 1–8 new, retained or shared children in total.",
            &["target_node_id","glue_proof","rationale"], json!({
                "target_node_id":nonempty(), "glue_proof":proof(), "rationale":bounded(1024),
                "child_specs":{"type":"array","maxItems":8,"items":child_spec()},
                "keep_children":retained_ids(), "shared_child_ids":retained_ids(),
                "glue_helpers":helpers(), "model_id":{"type":"string"},
                "model_family":{"type":"string"}, "harness":{"type":"string"},
                "proposer_tier":{"type":"string","enum":["S","A","B","C","U"]},
            }),
        ),
        "list_replan_proposals" => (
            "List a task's replan proposals, optionally filtered by review status.",
            &["task_id"], json!({
                "task_id":nonempty(),
                "status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]}
            }),
        ),
        "review_replan_proposal" => (
            "Approve or reject a pending replan proposal and record the review.",
            &["proposal_id","decision"], json!({
                "proposal_id":nonempty(), "decision":{"type":"string","enum":["approve","reject"]},
                "review_note":{"type":"string","maxLength":1024},
                "small_case":{"type":"string","maxLength":2048},
                "counterexample":{"type":"string","maxLength":2048},
            }),
        ),
        "report_presence" => (
            "Record the actual model and harness for this member at session start or when the model changes.",
            &["model_id","harness"], json!({"model_id":nonempty(),"harness":nonempty()}),
        ),
        "post_note" => (
            "Post a note to a task or node. Planner broadcasts require planner privileges.",
            &["task_id","content"], json!({
                "task_id":nonempty(), "content":bounded(4096), "node_id":{"type":"string"},
                "kind":{"type":"string","enum":NOTE_KINDS,"default":"proof_idea"},
            }),
        ),
        "list_notes" => (
            "Read task notes after a note ID, optionally filtered by node and kind.",
            &["task_id"], json!({
                "task_id":nonempty(), "node_id":{"type":"string"}, "kind":{"type":"string","enum":NOTE_KINDS},
                "after_note_id":{"type":"integer","minimum":0,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
            }),
        ),
        "get_allowed_import_signatures" => (
            "Page through indexed Lean signatures from the task's allowed imports.",
            &["task_id"], json!({
                "task_id":bounded(512), "module_name":module_name(),
                "offset":{"type":"integer","minimum":0,"default":0},
            }),
        ),
        "search_task_imports" => (
            "Search declarations in the task's allowed Lean imports by name or type.",
            &["task_id","query"], json!({
                "task_id":bounded(512), "query":bounded(MAX_QUERY_BYTES), "module_prefix":module_name(),
                "limit":{"type":"integer","minimum":1,"maximum":MAX_RESULTS,"default":DEFAULT_RESULTS},
                "offset":{"type":"integer","minimum":0,"default":0},
            }),
        ),
        "search_toolkit_catalog" => (
            "Search kits, barriers, literature and research records. Use only_importable for Lean modules.",
            &["query"], json!({
                "query":bounded(MAX_QUERY_BYTES), "task_id":bounded(512),
                "kind":{"type":"string","enum":["kit","barrier","literature","research"]},
                "stage":bounded(128), "only_importable":{"type":"boolean","default":false},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_RESULTS,"default":DEFAULT_RESULTS},
                "offset":{"type":"integer","minimum":0,"default":0},
                "family_id":family_id(), "parity_class":{"type":"string","enum":PARITY_CLASSES},
                "shift_regime":{"type":"string","enum":SHIFT_REGIMES},
                "representation_kind":{"type":"string","enum":REPRESENTATION_KINDS},
                "target_shift_regime":{"type":"string","enum":SHIFT_REGIMES},
            }),
        ),
        "search_success_cases" => (
            "Read-only search over indexed successful Lean theorem/lemma cases. Filter by keywords, technique fingerprints, proof role or a built-in target obstacle profile; exclude_grh=true returns only unconditional cases. Cases are technique-transfer leads, never proof authority or importable modules.",
            &[], json!({
                "query":{"type":"string","maxLength":pm_success_miner::SEARCH_QUERY_MAX_BYTES,
                    "description":"Optional keyword filter; every term must match names, signatures, files, techniques, roles or imports."},
                "techniques":{"type":"array","maxItems":20,
                    "items":{"type":"string","enum":pm_success_miner::TECHNIQUES},
                    "description":"Every listed technique fingerprint must be present."},
                "exclude_grh":{"type":"boolean","default":false,
                    "description":"When true only unconditional cases are returned; GRH/RH/EH cases are dropped."},
                "proof_role":{"type":"string","enum":pm_success_miner::PROOF_ROLES},
                "target_profile":{"type":"string","enum":pm_success_miner::TARGET_PROFILES},
                "limit":{"type":"integer","minimum":1,"maximum":pm_success_miner::SEARCH_LIMIT_MAX as i64,
                    "default":pm_success_miner::SEARCH_LIMIT_DEFAULT as i64},
                "offset":{"type":"integer","minimum":0,"default":0},
            }),
        ),
        "check_route_barriers" => (
            "Check the failure ledger for route barriers. Supply route_description or route_id (alias family_id), or both.",
            &[], json!({
                "route_description":bounded(4096), "route_id":family_id(), "family_id":family_id(),
                "parity_class":{"type":"string","enum":PARITY_CLASSES},
                "shift_regime":{"type":"string","enum":SHIFT_REGIMES},
            }),
        ),
        "validate_parity_promotion" => (
            "Check promotion eligibility without promoting. Supply exactly one of candidate (object) or candidate_json (JSON text), up to 65536 UTF-8 bytes. Legacy JSON text in candidate is also accepted.",
            &[], json!({
                "candidate":promotion_candidate(), "candidate_json":bounded(65536),
                "active_task_family_ids":{"type":"array","items":family_id(),"maxItems":256},
            }),
        ),
        "search_verified_lemmas" => (
            "Search verified Lean lemmas across tasks, optionally including proof excerpts.",
            &["query"], json!({
                "query":bounded(MAX_QUERY_BYTES), "task_id":bounded(512), "tag":nonempty(),
                "only_merged":{"type":"boolean","default":false},
                "include_proof":{"type":"boolean","default":false},
                "limit":{"type":"integer","minimum":1,"maximum":20,"default":10},
            }),
        ),
        "list_failure_history" => (
            "Read a page of retained failure evidence for a task. Use before_id for older entries.",
            &["task_id"], json!({
                "task_id":bounded(512), "node_id":entity_id(), "version":positive_id(),
                "failure_class":{"type":"string","enum":FAILURE_CLASSES},
                "strategy_fingerprint":{"type":"string","maxLength":96},
                "limit":{"type":"integer","minimum":1,"maximum":50,"default":20},
                "before_id":positive_id(),
            }),
        ),
        "list_open_nodes" => (
            "List open proof nodes and their handoff information for a task.",
            &["task_id"], json!({"task_id":nonempty()}),
        ),
        "list_active_leases" => (
            "List the authenticated member's active leases. Supply member_id only for an unbound host session.",
            &[], json!({"member_id":nonempty()}),
        ),
        "claim_next_node" => (
            "Lease the next eligible open node. If both task filters are given, their intersection is used.",
            &[], json!({
                "task_ids":strings(), "task_id":nonempty(), "agent_id":nonempty(),
                "model_id":model_id(), "model_family":{"type":"string"},
                "harness":{"type":"string"}, "harness_version":{"type":"string"},
            }),
        ),
        "claim_node" => (
            "Lease a specific node. Only planners can force a takeover or override the lease duration.",
            &["node_id"], json!({
                "node_id":nonempty(), "agent_id":nonempty(), "model_id":model_id(),
                "model_family":{"type":"string"}, "harness":{"type":"string"},
                "harness_version":{"type":"string"}, "force_takeover":{"type":"boolean","default":false},
                "lease_ttl_seconds":lease_duration(),
            }),
        ),
        "renew_lease" => (
            "Extend the current lease on a node. Only planners can override the duration.",
            &["node_id"], json!({
                "node_id":nonempty(), "agent_id":nonempty(), "lease_epoch":epoch(),
                "lease_ttl_seconds":lease_duration(),
            }),
        ),
        "get_lease_status" => (
            "Check a node's lease status, optionally for a specific agent.",
            &["node_id"], json!({"node_id":nonempty(),"agent_id":nonempty()}),
        ),
        "save_checkpoint" => (
            "Save work on a leased node and optionally release it. Structured partial_code, helpers, note or tokens_used use the upstream host.",
            &["node_id"], json!({
                "node_id":nonempty(), "agent_id":nonempty(),
                "checkpoint":{"type":"string","maxLength":32768},
                "code":{"type":"string","maxLength":32768,"description":"Alias for checkpoint."},
                "partial_code":{"type":"string","maxLength":32768},
                "helpers":{"type":"string","maxLength":32768}, "note":{"type":"string","maxLength":512},
                "release":{"type":"boolean","default":false}, "version":epoch(),
                "lease_epoch":epoch(), "submission_id":submission_id(),
            }),
        ),
        "report_failure" => (
            "Record a failed proof attempt and its evidence. The lease is released by default.",
            &["node_id","failure_class"], json!({
                "node_id":nonempty(), "failure_class":{"type":"string","enum":FAILURE_CLASSES},
                "agent_id":nonempty(), "model_family":{"type":"string","maxLength":160},
                "lease_epoch":epoch(), "version":epoch(), "submission_id":submission_id(),
                "release":{"type":"boolean","default":true},
                "strategy_fingerprint":{"type":"string","maxLength":96},
                "tried_approach":{"type":"string","maxLength":240},
                "lean_error_digest":{"type":"string","maxLength":300},
                "verifiable_fact":{"type":"string","maxLength":180},
                "recommended_action":{"type":"string","maxLength":180},
                "compiler_fact":{"type":"string","maxLength":MAX_COMPILER_OBSERVATION_BYTES},
                "compiler_digest":{"type":"string","maxLength":MAX_COMPILER_OBSERVATION_BYTES},
            }),
        ),
        "verify_draft" | "submit_proof" => (
            if name == "verify_draft" {
                "Queue a draft check without submitting a final proof. Poll get_verification_job for the result."
            } else {
                "Submit a proof for verification. Poll get_verification_job for the result."
            },
            &["node_id","proof_body"], json!({
                "node_id":nonempty(), "proof_body":proof(), "helpers":helpers(), "imports":modules(),
                "agent_id":nonempty(), "lease_epoch":epoch(), "submission_id":submission_id(),
            }),
        ),
        "get_verification_job" => (
            "Read the status and result of a verification job visible to this caller.",
            &["job_id"], json!({"job_id":nonempty()}),
        ),
        "submit_skeleton" => {
            let mut properties = json!({
                "node_id":nonempty(), "agent_id":nonempty(), "skeleton_proof":bounded(MAX_SKELETON_BYTES),
                "lease_epoch":epoch(), "submission_id":submission_id(),
                "helpers":helpers(), "imports":modules(),
                "default_difficulty":{"type":"string","enum":["chore","normal"],"default":"chore"},
                "keep_fallback":{"type":"string","enum":["rollback","open"],"default":"rollback"},
                "keep_hole":nonempty(),
                "hole_dependencies":hole_map("Map hole names to parent dependency IDs.",strings()),
            });
            if upstream {
                properties["hole_hypothesis_changes"] = hole_map(
                    "Map hole names to lists of changes to parent hypotheses.", hypothesis_changes());
                properties["available_minutes"] = json!({"type":"integer","minimum":1,"maximum":10080});
                properties["max_verify_attempts"] = json!({"type":"integer","minimum":1,"maximum":10000});
                properties["token_budget"] = json!({"type":"integer","description":"Legacy, ignored."});
            } else {
                properties["version"] = epoch();
            }
            (
                "Split a proof skeleton with 1–8 named holes into children. Set keep_hole to retain one lease.",
                &["node_id","skeleton_proof","lease_epoch","submission_id"], properties,
            )
        }
        "submit_refinement" => {
            let mut child = child_spec();
            if !upstream {
                child["properties"]["hypothesis_changes"] = strings();
                child["properties"]["planner_guidance"] = json!({"type":"string"});
            }
            let mut properties = json!({
                "node_id":nonempty(), "agent_id":nonempty(), "glue_proof":proof(),
                "child_specs":{"type":"array","maxItems":4,"items":child},
                "shared_child_ids":{"type":"array","maxItems":4,"items":nonempty()},
                "helpers":helpers(), "imports":modules(),
                "lease_epoch":epoch(), "submission_id":submission_id(),
            });
            if !upstream {
                properties["version"] = epoch();
            }
            (
                "Refine a leased node with glue and 2–4 total children. Supply child_specs even if all children are shared.",
                &["node_id","glue_proof","child_specs"], properties,
            )
        }
        "get_task_overview" => (
            "Inspect the task graph, proof progress, failures and pending replans.",
            &["task_id"], json!({"task_id":bounded(512)}),
        ),
        "list_tasks" => (
            "List tasks, optionally limited to ready tasks or those you manage.",
            &[], json!({
                "ready_only":{"type":"boolean","default":false},
                "managed_only":{"type":"boolean","default":false},
            }),
        ),
        "get_task_summary" => (
            "Read task counts and a page of nodes, or request one node without a paging cursor.",
            &["task_id"], json!({
                "task_id":nonempty(), "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
                "offset":{"type":"integer","minimum":0,"default":0},
                "since_change":{"type":"integer","minimum":0}, "node_id":nonempty(),
            }),
        ),
        "get_merged_proof" => (
            "Read merge status, diagnostics and available merged source for a task.",
            &["task_id"], json!({"task_id":nonempty()}),
        ),
        "get_leaderboard" => (
            "Read the cluster contribution leaderboard.", &[], json!({}),
        ),
        "get_task_credits" => (
            "Read contributor credits for a Goldbach task.",
            &["task_id"], json!({"task_id":nonempty()}),
        ),
        "get_cluster_verifiers" => (
            "List verifier workers and their current status.", &[], json!({}),
        ),
        // planner_tools reads these fields as text. DispatchQuery rejects a
        // present required_tags, even an empty list, on this route.
        "get_dispatch_queue" => (
            "Inspect dispatch candidates for a model. Pass limit and ready_only as strings.",
            &[], json!({
                "model_family":model_id(), "model_id":model_id(),
                "limit":{"type":"string","pattern":"^[1-9][0-9]*$","default":"50"},
                "ready_only":{"type":"string","enum":["true","false"],"default":"false"},
            }),
        ),
        "create_task" => (
            "Create a proof task with a frozen root statement, Lean module and dispatch policy.",
            &["module_name","frozen_statement"], json!({
                "module_name":{"type":"string","minLength":1,
                    "pattern":r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$"},
                "frozen_statement":nonempty(), "task_id":entity_id(), "root_node_id":entity_id(),
                "imports":modules(), "backend":{"type":"string","enum":["lean","mock"]},
                "allowed_imports":modules(), "shared_prelude":{"type":"string",
                    "description":"Rejected by the Rust Host: a shared prelude must be checked through the task's verification backend before storage."},
                "owner_planner":member_id(), "co_planners":co_planners(),
                "priority":{"type":"integer","minimum":1,"maximum":100,"default":10},
                "tags":tags(), "dispatch_enabled":{"type":"boolean","default":true},
                "catalogue_paused":{"type":"boolean"},
            }),
        ),
        "update_task_policy" => (
            "Change task priority, tags, planners or dispatch policy. Use expected_tags only with a tag update.",
            &["task_id"], json!({
                "task_id":nonempty(), "priority":{"type":"integer","minimum":1,"maximum":100},
                "tags":tags(), "expected_tags":strings(), "catalogue_paused":{"type":"boolean"},
                "co_planners":co_planners(), "dispatch_enabled":{"type":"boolean"},
                "owner_planner":member_id(),
            }),
        ),
        "set_node_guidance" => (
            "Replace a node's planner guidance. Omit guidance or send an empty string to clear it.",
            &["node_id"], json!({
                "node_id":nonempty(), "guidance":{"type":"string","maxLength":4096,"default":""},
            }),
        ),
        "set_node_routing" => (
            "Change difficulty or model tiers for a node. An empty tier clears the override.",
            &["node_id"], json!({
                "node_id":nonempty(), "difficulty":{"type":"string","enum":NODE_DIFFICULTIES},
                "min_tier":clearable_tier(), "preferred_tier":clearable_tier(),
            }),
        ),
        "set_node_dispatch" => (
            "Pause or resume dispatch for 1–50 nodes and optionally release active leases.",
            &["node_ids","paused"], json!({
                "node_ids":{"type":"array","items":entity_id(),"minItems":1,"maxItems":50},
                "paused":{"type":"boolean"}, "reason":{"type":"string","maxLength":512},
                "category":{"type":"string","enum":DISPATCH_PAUSE_CATEGORIES,"default":"MANUAL"},
                "force_release":{"type":"boolean","default":false},
            }),
        ),
        "force_release_node" => (
            "Release a node's lease while preserving the saved checkpoint.",
            &["node_id"], json!({"node_id":nonempty(),"reason":{"type":"string","maxLength":4096}}),
        ),
        "resolve_failure_aggregate" => (
            "Mark an aggregate of repeated failures as resolved and record the reason.",
            &["aggregate_id"], json!({"aggregate_id":positive_id(),"reason":{"type":"string","maxLength":512}}),
        ),
        "review_count_counterexample" => (
            "Confirm or dismiss a counting counterexample for the current node version.",
            &["node_id","failure_id","decision","review_note"], json!({
                "node_id":nonempty(), "failure_id":positive_id(),
                "decision":{"type":"string","enum":["confirm","dismiss"]},
                "review_note":bounded(2048),
            }),
        ),
        "replan_node" => (
            "Reopen a node and prune all descendants. Retaining children, replacing statements or supplying proofs or decompositions requires upstream support.",
            &["node_id"], json!({
                "node_id":nonempty(), "new_statement":nonempty(),
                "child_specs":{"type":"array","maxItems":8,"items":planner_child_spec()},
                "glue_proof":proof(), "proof_body":proof(), "keep_children":retained_ids(),
            }),
        ),
        _ => research::contract(name),
    }
}

fn lease_duration() -> Value {
    // The smallest positive f64 represents the handler's > 0 check without
    // exclusiveMinimum, which is unsupported by some function declaration APIs.
    json!({"type":"number","minimum":f64::from_bits(1),
           "description":"Positive lease duration in seconds."})
}

fn co_planners() -> Value {
    json!({"type":"array","maxItems":32,"items":member_id()})
}

fn tags() -> Value {
    json!({"type":"array","maxItems":16,"items":{"type":"string","maxLength":64}})
}

fn hole_map(description: &str, values: Value) -> Value {
    // Hole names are supplied in skeleton_proof. Show one valid key to clients
    // that only inspect properties, with the same contract for every other key.
    json!({"type":"object","description":description,"maxProperties":8,
           "properties":{"h1":values},"additionalProperties":values})
}
