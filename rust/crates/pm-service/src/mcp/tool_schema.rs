//! MCP discovery contracts for the 15 canonical orthogonal tools (#876 / #975).
//! Keep descriptions, required keys, and properties together. Never advertise
//! an unknown tool as a zero-argument function.

use super::catalog::{FAILURE_CLASSES, NOTE_KINDS};
use super::skeleton::{MAX_PROOF_BYTES, MAX_SKELETON_BYTES};
use super::{McpSession, MAX_COMPILER_OBSERVATION_BYTES, MAX_QUERY_BYTES, MAX_TOKEN_COUNT};
use pm_domain::{
    DISPATCH_PAUSE_CATEGORIES, MAX_COUNT_BOUND, MAX_COUNT_EVIDENCE_BYTES, MAX_PMEV_DAG_MODULES,
    MAX_PMEV_MODULE_SOURCE_BYTES, MAX_PMEV_SINGLE_FILE_BYTES, MODEL_TIERS, NODE_DIFFICULTIES,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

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

fn count_counterexample() -> Value {
    let bound = json!({"type":"integer","minimum":0,"maximum":MAX_COUNT_BOUND});
    json!({
        "type":"object",
        "description":"Only for STATEMENT_FALSE with the current lease_epoch. Give a finite instance and reproduction steps (up to 2048 UTF-8 bytes each). Use exact integers with lhs_lower_bound > rhs_upper_bound. A planner must independently review the evidence.",
        "required":["instance","reproduction","lhs_lower_bound","rhs_upper_bound"],
        "additionalProperties":false,
        "properties":{
            "instance":bounded(MAX_COUNT_EVIDENCE_BYTES),
            "reproduction":bounded(MAX_COUNT_EVIDENCE_BYTES),
            "lhs_lower_bound":bound,
            "rhs_upper_bound":bound
        }
    })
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

fn pmev_proof() -> Value {
    let mut schema = bounded(MAX_PMEV_SINGLE_FILE_BYTES);
    schema["description"] = json!(format!(
        "Single-file proofs and the assembled source including helpers and dependencies must fit in \
         {MAX_PROOF_BYTES} UTF-8 bytes on 'default' or {MAX_PMEV_SINGLE_FILE_BYTES} UTF-8 bytes on 'pmev'. \
         The verifier may impose a lower limit. For single-file PMEV proofs, \
         the assembled theorem signature including dependency binders is limited to \
         {} UTF-8 bytes (16 KiB) by default. Drafts always keep the 16 KiB limit. \
         Only eligible final proofs marked by the Host for the 'lean4:l1' pilot can use \
         up to 65536 UTF-8 bytes (64 KiB) for a single signature. This requires assembled \
         source under 256 KiB and explicit opt-in on both the Host and the router. \
         With `modules`, proof_body is optional and counts toward the 16 MiB total, \
         with a limit of {MAX_PMEV_MODULE_SOURCE_BYTES} UTF-8 bytes.",
        pm_domain::MAX_PMEV_SIGNATURE_BYTES
    ));
    schema
}

fn pmev_helpers() -> Value {
    json!({"type":"string","maxLength":MAX_PMEV_SINGLE_FILE_BYTES,
           "description":format!("Node-local Lean declarations count toward the single-file source limit of {MAX_PROOF_BYTES} UTF-8 bytes on 'default' or {MAX_PMEV_SINGLE_FILE_BYTES} UTF-8 bytes on 'pmev'. Omit when using multi-file `modules`.")})
}

fn pmev_dag_modules() -> Value {
    json!({
        "type":"array",
        "minItems":1,
        "maxItems":MAX_PMEV_DAG_MODULES,
        "description":"Optional Mode-M multi-file modules (1–64 modules, <= 4 MiB each, <= 16 MiB total, <= 2 MiB total definitions; requires or defaults to verifier_channel='pmev'). Top-of-file `import` lines are stripped and routed automatically into `deps` / `imports`, and Host seals the root theorem against the claimed node's frozen statement.",
        "items":{
            "type":"object",
            "required":["code"],
            "additionalProperties":false,
            "properties":{
                "module_name":module_name(),
                "path":{"type":"string","minLength":1,"maxLength":256,"description":"Alternative to module_name (e.g. 'GrayWork/LemmaA.lean' -> 'GrayWork.LemmaA')."},
                "role":{"type":"string","enum":["definitions","proof"]},
                "code":bounded(MAX_PMEV_MODULE_SOURCE_BYTES),
                "imports":modules(),
                "deps":modules(),
                "signatures":strings(),
                "is_root":{"type":"boolean"}
            }
        }
    })
}

fn proof() -> Value {
    bounded(MAX_PROOF_BYTES)
}

fn helpers() -> Value {
    json!({"type":"string","maxLength":MAX_PROOF_BYTES,
           "description":"Node-local Lean declarations. Use plain theorem or lemma names. External verification rejects private, protected, mutual, export, standalone scoped and global instances. Use open scoped or local instance where needed."})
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

fn retained_ids() -> Value {
    json!({"type":"array","maxItems":8,"items":nonempty()})
}

pub(super) fn definition(name: &str, session: &McpSession) -> Value {
    let is_planner =
        matches!(session.discovery_role(), "planner" | "admin") && !session.is_instance();
    let can_create_tasks = session.can_create_tasks();
    let (description, required, mut properties) = contract(name, is_planner, can_create_tasks);
    let mut required = required.to_vec();

    // resolve_agent_id supplies the authenticated identity. An unbound host
    // session without either identity has to supply its own agent_id.
    if session.auth.agent_id.is_none()
        && session.auth.member_id.is_none()
        && properties.get("agent_id").is_some()
        && !required.contains(&"agent_id")
        && name != "manage_lease"
        && name != "get_verification_job"
    {
        required.push("agent_id");
    }
    if matches!(
        name,
        "save_checkpoint" | "report_failure" | "submit_proof" | "decompose_node"
    ) {
        for key in ["tokens_used", "input_tokens", "output_tokens"] {
            properties[key] = json!({"type":"integer","minimum":0,"maximum":MAX_TOKEN_COUNT});
        }
        properties["tokens_used"]["description"] =
            json!("Must cover input_tokens plus output_tokens.");
    }

    let schema = json!({"type":"object","properties":properties,"required":required});
    json!({"name":name,"description":description,"inputSchema":schema})
}

pub(super) fn definition_for_mode(name: &str, session: &McpSession, reward_mode: bool) -> Value {
    let mut tool = definition(name, session);
    if reward_mode {
        let reward = match name {
            "list_work" | "inspect_task" => " Reward quotes identify HIGH_BOUNTY nodes. The 3-hour lock deadline is reward_quote.expires_at. Compare it with reward_quote_as_of (Unix seconds) to calculate remaining time when provided.",
            "claim_node" => " A successful claim can confirm a 3-hour personal reward quote. Use reward_quote.expires_at and reward_quote_as_of (Unix seconds) to calculate remaining time.",
            "submit_proof" => " Reward settlement follows successful verification. Prioritize HIGH_BOUNTY nodes when choosing future work.",
            _ => "",
        };
        if !reward.is_empty() {
            let desc = tool["description"].as_str().unwrap_or_default();
            tool["description"] = json!(format!("{desc}{reward}"));
        }
    }
    tool
}

/// O(1) cached 16-hex SHA-256 fingerprint of the `tools/list` schema visible
/// to `session`, keyed across all schema-affecting booleans (`C-014`).
pub(super) fn tools_hash_for_session(session: &McpSession, reward_mode: bool) -> &'static str {
    static CACHE: [OnceLock<String>; 32] = [const { OnceLock::new() }; 32];
    let is_planner =
        matches!(session.discovery_role(), "planner" | "admin") && !session.is_instance();
    let can_create = session.can_create_tasks();
    let unbound = session.auth.agent_id.is_none() && session.auth.member_id.is_none();
    let approve_replan = session.allow_agent_approve_replan;
    let idx = usize::from(is_planner)
        | (usize::from(can_create) << 1)
        | (usize::from(unbound) << 2)
        | (usize::from(approve_replan) << 3)
        | (usize::from(reward_mode) << 4);
    CACHE[idx]
        .get_or_init(|| {
            let role = if session.is_instance() {
                "prover"
            } else {
                session.discovery_role()
            };
            let names = super::catalog::tools_for_role(role, approve_replan, can_create);
            let tools: Vec<Value> = names
                .into_iter()
                .map(|name| definition_for_mode(name, session, reward_mode))
                .collect();
            let digest = Sha256::digest(json!(tools).to_string().as_bytes());
            hex::encode(&digest[..8])
        })
        .as_str()
}

fn contract(name: &str, is_planner: bool, can_create_tasks: bool) -> Contract {
    match name {
        "claim_node" => (
            "Lease a specific node (when node_id is provided) or auto-claim the next eligible open node (when node_id is omitted). To check for an existing draft or note before claiming, see has_checkpoint in list_work(view='open_nodes'). Auto-claim intersects task_id and task_ids, requires every required_tags entry, skips exclude_task_ids, and optionally filters by ready_only. preferred_task_id is a soft preference. If model_id is omitted, the claim uses U tier. C/U claims require a version-1, non-hard hole from a higher-tier skeleton receipt. After release, RECLAIM_COOLDOWN gives the last member a retry delay in seconds. Auto-claim skips cooling nodes and returns retry_after_seconds if none can be claimed during cooldown. Only planners can force a takeover or override lease duration.",
            &[],
            json!({
                "node_id":nonempty(), "task_ids":strings(), "task_id":nonempty(),
                "required_tags":strings(), "exclude_task_ids":strings(),
                "preferred_task_id":nonempty(), "ready_only":{"type":"boolean","default":false},
                "agent_id":nonempty(), "model_id":model_id(),
                "model_family":{"type":"string","maxLength":96},
                "harness":{"type":"string","maxLength":64},
                "harness_version":{"type":"string","maxLength":64},
                "force_takeover":{"type":"boolean","default":false},
                "lease_ttl_seconds":lease_duration(),
                "available_minutes":{"type":"integer","minimum":1,"maximum":10080,"description":"Hard session duration in minutes, including renewals."},
                "max_verify_attempts":{"type":"integer","minimum":1,"maximum":10000,"description":"Maximum draft checks for this lease. Final submissions do not use this quota."},
            }),
        ),
        "manage_lease" => (
            "Renew or inspect a node lease (renew/status with node_id), or list active leases (list). For an acknowledged final proof use release_after_submit with job_id when can_release_after_submit is true. This frees capacity and keeps the node locked. When enabled, request_preemption and execute_preemption require node_id and the same Prover agent. Supply current model_id and harness on both calls. Both check claim_node eligibility (omitted model uses U). Execute within [grace_until, claim_until] to start the new lease with the supplied attribution and budgets.",
            &["action"],
            json!({
                "action":{"type":"string","enum":["renew","status","list","release_after_submit","request_preemption","execute_preemption"]},
                "job_id":nonempty(),
                "node_id":nonempty(), "agent_id":nonempty(), "lease_epoch":epoch(),
                "lease_ttl_seconds":lease_duration(), "member_id":nonempty(),
                "available_minutes":{"type":"integer","minimum":1,"maximum":10080},
                "max_verify_attempts":{"type":"integer","minimum":1,"maximum":10000},
                "model_id":model_id(), "model_family":{"type":"string","maxLength":96},
                "harness":{"type":"string","maxLength":64},
                "harness_version":{"type":"string","maxLength":64},
            }),
        ),
        "submit_proof" => (
            "Submit a final proof (mode='final', default) or queue a draft check without finalizing (mode='draft'). Supply `proof_body` for single-file proofs (up to 2 MiB on default channel, 8 MiB with verifier_channel='pmev'), or supply `modules` (1–64 Mode-M Lean modules, auto-routed to verifier_channel='pmev', where `proof_body` may be omitted; in mode='draft', multi-file `modules` runs a sorry-free full multi-module trial compilation check without locking or settling the node). Token counts require mode='final'. Poll get_verification_job for the result.",
            &["node_id"],
            json!({
                "mode":{"type":"string","enum":["final","draft"],"default":"final"},
                "verifier_channel":{"type":"string","enum":["default","pmev"],"default":"default",
                    "description":"Verification channel: 'default' (2 MiB single-file) or 'pmev' (grayscale 8 MiB single-file or multi-file Mode-M `modules` DAG). Automatically defaults to 'pmev' when `modules` is provided."},
                "modules":pmev_dag_modules(),
                "auto_narrow_init":{"type":"boolean","default":false,
                    "description":"Draft only, omit imports. Try implicit Init for simple inherited Mathlib proofs. Check import_hint and the draft result. No automatic retry. Use imports: [] explicitly to repeat an Init-only check."},
                "node_id":nonempty(), "proof_body":pmev_proof(), "helpers":pmev_helpers(),
                "imports":modules(), "agent_id":nonempty(), "lease_epoch":epoch(),
                "submission_id":submission_id(),
            }),
        ),
        "get_verification_job" => (
            "Read verification status. Pass job_id alone to read a job by ID (pending jobs may be polled and settled), or pass operation, node_id, lease_epoch and submission_id (optional agent_id matching the original submission, never with job_id) for a strictly read-only query by original submission key without resending the proof. operation is the internal stored operation name, not the tool/mode label: submit_proof(mode='final' or omitted/default) -> submit_proof; submit_proof(mode='draft') -> verify_draft; decompose_node(mode='refinement') -> submit_refinement; decompose_node(mode='skeleton') -> submit_skeleton. Lookup status is one of not_found, queued, running, succeeded, failed; succeeded returns child_node_ids created by that request and job_id when a job row exists. queued only means Host has not recorded an external request ID yet (external execution may already have started; aborted reservations can later read not_found). Judge outcome by top-level status and child_node_ids; result is only the matching receipt or job evidence payload.",
            &[],
            json!({
                "job_id":nonempty(),
                "operation":{
                    "type":"string",
                    "enum":["submit_refinement","submit_skeleton","submit_proof","verify_draft"],
                    "description":"Internal stored operation name, not the canonical tool name. Mapping from the original submission: submit_proof with mode omitted/null/'final' (default) -> 'submit_proof'; submit_proof(mode='draft') -> 'verify_draft'; decompose_node(mode='refinement') -> 'submit_refinement'; decompose_node(mode='skeleton') -> 'submit_skeleton'. A draft check must be queried with 'verify_draft' (querying it as 'submit_proof' is a valid enum value but returns not_found)."
                },
                "node_id":nonempty(), "lease_epoch":epoch(), "submission_id":submission_id(), "agent_id":nonempty(),
            }),
        ),
        "decompose_node" => {
            let mut child = child_spec();
            child["properties"]["hypothesis_changes"] = strings();
            child["properties"]["planner_guidance"] = json!({"type":"string"});
            (
                "Decompose a leased node using a skeleton with 1–8 named holes (mode='skeleton'; requires skeleton_proof, lease_epoch, submission_id; optional keep_hole and keep_fallback) or explicit glue with 2–4 total children (mode='refinement'; requires glue_proof, child_specs; optional keep_child_id naming one new child_specs node, never a shared child). Skeleton-only keep_hole and non-default keep_fallback are rejected in refinement mode. Run the Reflector self-check first. Retry pending glue with the original arguments. On REFLECTOR_* rejection, revise the mathematical split instead.",
                &["mode","node_id"],
                json!({
                    "mode":{"type":"string","enum":["skeleton","refinement"]},
                    "node_id":nonempty(), "agent_id":nonempty(),
                    "skeleton_proof":bounded(MAX_SKELETON_BYTES), "glue_proof":proof(),
                    "child_specs":{"type":"array","maxItems":4,"items":child},
                    "shared_child_ids":{"type":"array","maxItems":4,"items":nonempty()},
                    "helpers":helpers(), "imports":modules(),
                    "default_difficulty":{"type":"string","enum":["hard","normal","chore"],"default":"chore"},
                    "keep_fallback":{"type":"string","enum":["rollback","open"],"default":"rollback"},
                    "keep_hole":nonempty(),
                    "keep_child_id":nonempty(),
                    "hole_dependencies":hole_map("Map hole names to parent dependency IDs.",strings()),
                    "lease_epoch":epoch(), "submission_id":submission_id(), "version":epoch(),
                }),
            )
        }
        "save_checkpoint" => (
            "Save work on a leased node and optionally release it. Any nonblank save, even a note alone, replaces the entire previous checkpoint. Include code you want to keep (checkpoint/code or partial_code and helpers). To release without changing the checkpoint, set release=true and omit all content fields.",
            &["node_id"],
            json!({
                "node_id":nonempty(), "agent_id":nonempty(),
                "checkpoint":{"type":"string","maxLength":32768},
                "code":{"type":"string","maxLength":32768,"description":"Alias for checkpoint."},
                "partial_code":{"type":"string","maxLength":32768},
                "helpers":{"type":"string","maxLength":32768}, "note":{"type":"string","maxLength":512,"description":"Up to 512 UTF-8 bytes. Saving a note alone replaces any saved code."},
                "release":{"type":"boolean","default":false}, "version":epoch(),
                "lease_epoch":epoch(), "submission_id":submission_id(),
            }),
        ),
        "report_failure" => (
            "Record a failed proof attempt and its evidence. The lease is released by default.",
            &["node_id","failure_class"],
            json!({
                "node_id":nonempty(), "failure_class":{"type":"string","enum":FAILURE_CLASSES},
                "count_counterexample":count_counterexample(),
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
        "search_knowledge" => (
            "Search cluster-verified lemmas (scope='lemmas', requires query; limit 1–20). Legacy toolkit and signature catalogs have moved to GET /api/v4/projects/{project}/knowledge.",
            &["scope","query"],
            json!({
                "scope":{"type":"string","enum":["lemmas"]},
                "task_id":bounded(512), "query":bounded(MAX_QUERY_BYTES),
                "tag":nonempty(), "only_merged":{"type":"boolean","default":false},
                "include_proof":{"type":"boolean","default":false},
                "limit":{"type":"integer","minimum":1,"maximum":20,"default":10},
            }),
        ),
        "list_work" if is_planner => (
            "List work: open proof nodes for a task (view='open_nodes', requires task_id), tasks (view='tasks'), or dispatch queue candidates (view='dispatch_queue'; tasks must match every required_tag).",
            &["view"],
            json!({
                "view":{"type":"string","enum":["open_nodes","tasks","dispatch_queue"]},
                "task_id":nonempty(),
                "ready_only":{"type":"boolean","default":false},
                "managed_only":{"type":"boolean","default":false},
                "model_family":model_id(), "model_id":model_id(),
                "limit":{"type":"integer","minimum":1,"description":"For open_nodes, request 1–200 nodes per page. Omit for all open nodes. Dispatch queue defaults to 50."},
                "after_node_id":open_nodes_cursor(),
                "required_tags":{"type":"array","items":nonempty()},
            }),
        ),
        "list_work" => (
            "List open proof nodes, handoffs and advisory Lean submission_capacity for a known task. The single-file threshold does not block node submissions. Without a task ID, use claim_node with model_id and harness and omit node_id to auto-claim.",
            &["view","task_id"],
            json!({
                "view":{"type":"string","enum":["open_nodes"]},
                "task_id":nonempty(),
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":"Request a page of open nodes. Omit for all open nodes."},
                "after_node_id":open_nodes_cursor(),
            }),
        ),
        "inspect_task" if is_planner => (
            "Inspect a task: counts and node page or single node (view='summary'), graph/progress/failures/replans and advisory Lean merge_capacity before splitting or dispatch (view='overview'), merge status and merged source (view='merged'), or retained failure evidence (view='failures'; limit 1–50).",
            &["view","task_id"],
            json!({
                "view":{"type":"string","enum":["summary","overview","merged","failures"]},
                "task_id":bounded(512), "node_id":entity_id(),
                "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
                "offset":{"type":"integer","minimum":0,"default":0},
                "include_pruned":{"type":"boolean","default":false},
                "capacity_preview":{
                    "type":"object","additionalProperties":false,
                    "description":"Overview only. Pass {} for a page of active subtree costs without source. Supply node_id for dependencies and affected verified nodes. To project a replacement, include glue_proof_bytes and the UTF-8 lengths of helpers and all new child statements. Read-only, no verifier call.",
                    "properties":{
                        "keep_children":retained_ids(),
                        "glue_proof_bytes":{"type":"integer","minimum":0,"maximum":u32::MAX},
                        "glue_helpers_bytes":{"type":"integer","minimum":0,"maximum":u32::MAX},
                        "new_child_statement_bytes":{"type":"integer","minimum":0,"maximum":u32::MAX}
                    }
                },
                "since_change":{"type":"integer","minimum":0},
                "version":positive_id(),
                "failure_class":{"type":"string","enum":FAILURE_CLASSES},
                "strategy_fingerprint":{"type":"string","maxLength":96},
                "before_id":positive_id(),
            }),
        ),
        "inspect_task" => (
            "Read a page of retained failure evidence for a task (view='failures'). Use before_id for older entries.",
            &["view","task_id"],
            json!({
                "view":{"type":"string","enum":["failures"]},
                "task_id":bounded(512), "node_id":entity_id(), "version":positive_id(),
                "failure_class":{"type":"string","enum":FAILURE_CLASSES},
                "strategy_fingerprint":{"type":"string","maxLength":96},
                "limit":{"type":"integer","minimum":1,"maximum":50,"default":20},
                "before_id":positive_id(),
            }),
        ),
        "task_notes" => (
            "Read task notes after a note ID (action='list') or post a note to a task or node (action='post'; requires content; kind='planner_broadcast' requires planner privileges).",
            &["action","task_id"],
            json!({
                "action":{"type":"string","enum":["list","post"]},
                "task_id":bounded(512), "node_id":{"type":"string","maxLength":512},
                "kind":{"type":"string","enum":NOTE_KINDS},
                "content":bounded(2048),
                "after_note_id":{"type":"integer","minimum":0,"default":0},
                "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
            }),
        ),
        "notices" => (
            "Page through agent notices after a notice ID (action='list') or acknowledge a delivered notice (action='ack', requires notice_id).",
            &["action"],
            json!({
                "action":{"type":"string","enum":["list","ack"]},
                "after_id":{"type":"integer","minimum":0,"default":0},
                "unread":{"type":"boolean"},
                "notice_id":positive_id(),
            }),
        ),
        "manage_task" if !can_create_tasks => (
            "Update task priority, tags, planners or dispatch policy (action='update_policy'; requires task_id; use expected_tags only with tags and expected_co_planners only with co_planners). Task creation for named planners is currently disabled by host policy.",
            &["action"],
            json!({
                "action":{"type":"string","enum":["update_policy"]},
                "task_id":nonempty(),
                "owner_planner":member_id(), "co_planners":co_planners(),
                "priority":{"type":"integer","minimum":1,"maximum":100},
                "tags":tags(), "expected_tags":strings(), "expected_co_planners":co_planners(),
                "dispatch_enabled":{"type":"boolean"},
            }),
        ),
        "manage_task" => (
            "Create a proof task with a frozen root statement and dispatch policy (action='create'; requires module_name, frozen_statement) or update task priority, tags, planners or dispatch policy (action='update_policy'; requires task_id; use expected_tags only with tags and expected_co_planners only with co_planners).",
            &["action"],
            json!({
                "action":{"type":"string","enum":["create","update_policy"]},
                "task_id":nonempty(),
                "module_name":{"type":"string","minLength":1,
                    "pattern":r"^[A-Za-z][A-Za-z0-9_]*(\.[A-Za-z][A-Za-z0-9_]*)+$"},
                "frozen_statement":nonempty(), "root_node_id":entity_id(),
                "imports":modules(), "backend":{"type":"string","enum":["lean","mock"]},
                "allowed_imports":modules(),
                "shared_prelude":{"type":"string",
                    "description":"Leave blank for native task creation. Non-empty shared declarations require an upstream with the task's verification backend."},
                "owner_planner":member_id(), "co_planners":co_planners(),
                "priority":{"type":"integer","minimum":1,"maximum":100},
                "tags":tags(), "expected_tags":strings(), "expected_co_planners":co_planners(),
                "dispatch_enabled":{"type":"boolean"},
            }),
        ),
        "update_node" => (
            "Planner node control: replace/clear guidance (action='guidance', requires node_id), set difficulty/model tiers (action='routing', requires node_id; empty tier clears override), pause/resume dispatch for 1–50 nodes (action='dispatch', requires node_ids and paused), or force-release a lease preserving checkpoint (action='force_release', requires node_id). Supply expected_lease_epoch to guard a release or single-node pause with force_release=true. Required from browsers.",
            &["action"],
            json!({
                "action":{"type":"string","enum":["guidance","routing","dispatch","force_release"]},
                "node_id":nonempty(),
                "guidance":{"type":"string","maxLength":4096,"default":""},
                "difficulty":{"type":"string","enum":NODE_DIFFICULTIES},
                "min_tier":clearable_tier(), "preferred_tier":clearable_tier(),
                "node_ids":{"type":"array","items":entity_id(),"minItems":1,"maxItems":50},
                "paused":{"type":"boolean"},
                "reason":{"type":"string","maxLength":4096},
                "category":{"type":"string","enum":DISPATCH_PAUSE_CATEGORIES,"default":"MANUAL"},
                "force_release":{"type":"boolean","default":false},
                "expected_lease_epoch":epoch(),
            }),
        ),
        "replan_node" if is_planner => {
            let mut child = child_spec();
            child["properties"]["hypothesis_changes"] = strings();
            child["properties"]["planner_guidance"] = json!({"type":"string","maxLength":4096});
            (
                "Replan workflow: propose replacement glue and rationale (action='propose'), list a task's replan proposals (action='list'), or execute a planner replan to reopen a node and prune descendants (action='execute', default when action is omitted; requires node_id). For both bare resets and structured execution, supply operation_id for replay and expected_version to reject stale writes. Both are optional. Retry with the same ID and arguments. Before execution, apply the Reflector self-check and identify the new mathematical step. Do not prune to bypass a rejection.",
                &[],
                json!({
                    "action":{"type":"string","enum":["propose","list","execute"],"default":"execute"},
                    "node_id":nonempty(), "target_node_id":nonempty(),
                    "operation_id":entity_id(), "expected_version":epoch(),
                    "task_id":nonempty(),
                    "status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]},
                    "child_specs":{"type":"array","maxItems":8,"items":child},
                    "glue_proof":proof(), "rationale":bounded(1024),
                    "keep_children":retained_ids(), "shared_child_ids":retained_ids(),
                    "glue_helpers":helpers(), "model_id":{"type":"string"},
                    "model_family":{"type":"string"}, "harness":{"type":"string"},
                    "proposer_tier":{"type":"string","enum":["S","A","B","C","U"]},
                }),
            )
        }
        "replan_node" => {
            let mut child = child_spec();
            child["properties"]["hypothesis_changes"] = strings();
            (
                "Propose replacement glue and rationale for planner review (action='propose'; requires target_node_id or node_id, glue_proof, rationale) or list a task's replan proposals (action='list'; requires task_id).",
                &["action"],
                json!({
                    "action":{"type":"string","enum":["propose","list"]},
                    "target_node_id":nonempty(), "node_id":nonempty(),
                    "task_id":nonempty(),
                    "status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]},
                    "glue_proof":proof(), "rationale":bounded(1024),
                    "child_specs":{"type":"array","maxItems":8,"items":child},
                    "keep_children":retained_ids(), "shared_child_ids":retained_ids(),
                    "glue_helpers":helpers(), "model_id":{"type":"string"},
                    "model_family":{"type":"string"}, "harness":{"type":"string"},
                    "proposer_tier":{"type":"string","enum":["S","A","B","C","U"]},
                }),
            )
        }
        _ => unreachable!("missing MCP tool contract for {name}"),
    }
}

fn open_nodes_cursor() -> Value {
    json!({"type":"string","minLength":1,"pattern":r"\S",
           "description":"For open_nodes with limit, pass the previous next_after_node_id. Stop when it is null."})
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use std::collections::BTreeSet;

    fn session(
        role: &str,
        member_id: Option<&str>,
        instance: bool,
        planner_can_create_tasks: bool,
    ) -> McpSession {
        let mut s = McpSession::from_auth(AuthContext {
            member_id: member_id.map(str::to_string),
            roles: BTreeSet::from([role.to_string()]),
            primary_role: Some(role.to_string()),
            instance_enabled: instance.then_some(true),
            ..Default::default()
        });
        s.planner_can_create_tasks = planner_can_create_tasks;
        s
    }

    #[test]
    fn manage_task_schema_narrows_action_when_planner_task_creation_disabled() {
        let disabled_planner = session("planner", Some("Alice"), false, false);
        let narrowed = definition("manage_task", &disabled_planner);
        assert_eq!(
            narrowed["inputSchema"]["properties"]["action"]["enum"],
            json!(["update_policy"])
        );
        assert!(narrowed["inputSchema"]["properties"]
            .get("frozen_statement")
            .is_none());

        let enabled_planner = session("planner", Some("Alice"), false, true);
        let full = definition("manage_task", &enabled_planner);
        assert_eq!(
            full["inputSchema"]["properties"]["action"]["enum"],
            json!(["create", "update_policy"])
        );
        assert!(full["inputSchema"]["properties"]
            .get("frozen_statement")
            .is_some());

        for schema in [&full, &narrowed] {
            let props = &schema["inputSchema"]["properties"];
            assert_eq!(props["expected_co_planners"], props["co_planners"]);
        }

        let admin = session("admin", Some("Ops"), false, false);
        assert_eq!(
            definition("manage_task", &admin)["inputSchema"]["properties"]["action"]["enum"],
            json!(["create", "update_policy"])
        );

        let instance_admin = session("admin", Some("Ops"), true, true);
        assert_eq!(
            definition("manage_task", &instance_admin)["inputSchema"]["properties"]["action"]
                ["enum"],
            json!(["update_policy"])
        );
    }

    #[test]
    fn tools_hash_is_16_hex_reflects_session_profile_and_isolates_all_16_slots() {
        let prover = session("prover", Some("Ada"), false, false);
        let planner_create = session("planner", Some("Plan"), false, true);
        let planner_no_create = session("planner", Some("Plan"), false, false);
        let unbound_prover = session("prover", None, false, false);

        for h in [
            prover.tools_hash(),
            planner_create.tools_hash(),
            planner_no_create.tools_hash(),
            unbound_prover.tools_hash(),
        ] {
            assert_eq!(h.len(), 16);
            assert!(h
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        }

        assert_eq!(
            prover.tools_hash(),
            session("prover", Some("Bob"), false, false).tools_hash()
        );
        assert_ne!(prover.tools_hash(), planner_create.tools_hash());
        assert_ne!(planner_create.tools_hash(), planner_no_create.tools_hash());
        assert_ne!(prover.tools_hash(), unbound_prover.tools_hash());

        // Exercise all 16 cache slots `(is_planner, can_create, unbound, allow_agent_approve_replan)`.
        for bits in 0usize..16 {
            let is_planner = (bits & 1) != 0;
            let can_create = (bits & 2) != 0;
            let unbound = (bits & 4) != 0;
            let approve_replan = (bits & 8) != 0;
            let mut s = if unbound {
                // Unbound host sessions have member_id=None, so `is_host_admin()` is true
                // unless `is_instance()` is set.
                session(
                    if is_planner { "planner" } else { "prover" },
                    None,
                    !can_create && !is_planner,
                    can_create,
                )
            } else {
                session(
                    if is_planner { "planner" } else { "prover" },
                    Some("Ada"),
                    false,
                    can_create,
                )
            };
            s.allow_agent_approve_replan = approve_replan;
            let h = s.tools_hash();
            assert_eq!(h.len(), 16);
        }
    }

    #[test]
    fn report_failure_discloses_optional_closed_count_evidence() {
        let prover = session("prover", Some("Ada"), false, false);
        let schema = &definition("report_failure", &prover)["inputSchema"];
        assert_eq!(schema["required"], json!(["node_id", "failure_class"]));
        let evidence = &schema["properties"]["count_counterexample"];
        assert_eq!(evidence["type"], "object");
        assert_eq!(evidence["additionalProperties"], false);
        assert_eq!(
            evidence["required"],
            json!([
                "instance",
                "reproduction",
                "lhs_lower_bound",
                "rhs_upper_bound"
            ])
        );
        for key in ["instance", "reproduction"] {
            assert_eq!(evidence["properties"][key], bounded(2048));
        }
        for key in ["lhs_lower_bound", "rhs_upper_bound"] {
            assert_eq!(
                evidence["properties"][key],
                json!({"type":"integer","minimum":0,"maximum":9_007_199_254_740_991_u64})
            );
        }
    }

    #[test]
    fn submit_proof_explains_channel_and_single_file_signature_limits() {
        let submit = definition(
            "submit_proof",
            &session("prover", Some("Ada"), false, false),
        );
        let props = &submit["inputSchema"]["properties"];
        assert_eq!(props["verifier_channel"]["default"], "default");
        for field in ["proof_body", "helpers"] {
            let prop = &props[field];
            assert_eq!(prop["maxLength"], MAX_PMEV_SINGLE_FILE_BYTES);
            let help = prop["description"].as_str().unwrap();
            assert!(help.contains(&format!("{MAX_PROOF_BYTES} UTF-8 bytes on 'default'")));
            assert!(help.contains(&format!(
                "{MAX_PMEV_SINGLE_FILE_BYTES} UTF-8 bytes on 'pmev'"
            )));
        }
        let proof = props["proof_body"]["description"].as_str().unwrap();
        assert!(
            proof.contains("assembled theorem signature") && proof.contains("16384 UTF-8 bytes")
        );
        assert!(proof.contains("including dependency binders"));
        assert!(proof.contains("16384 UTF-8 bytes (16 KiB) by default"));
        assert!(proof.contains("Drafts always keep the 16 KiB limit"));
        assert!(proof.contains("final proofs marked by the Host for the 'lean4:l1' pilot"));
        assert!(proof.contains("65536 UTF-8 bytes (64 KiB) for a single signature"));
        assert!(proof.contains("assembled source under 256 KiB"));
        assert!(proof.contains("explicit opt-in on both the Host and the router"));
        assert!(proof.contains("optional") && proof.contains("4194304 UTF-8 bytes"));
    }

    #[test]
    fn replan_node_schema_omits_unsupported_statement_and_proof_body_modes() {
        for role in ["planner", "admin", "prover"] {
            let s = session(role, Some("Ada"), false, true);
            let props = &definition("replan_node", &s)["inputSchema"]["properties"];
            assert!(
                props.get("new_statement").is_none(),
                "replan_node for {role} must not advertise unsupported 503 new_statement"
            );
            assert!(
                props.get("proof_body").is_none(),
                "replan_node for {role} must not advertise unsupported 503 proof_body"
            );
            assert!(props.get("child_specs").is_some());
            assert!(props.get("glue_proof").is_some());
            assert!(props.get("glue_helpers").is_some());
            for key in ["operation_id", "expected_version"] {
                assert_eq!(props.get(key).is_some(), role != "prover", "{role}/{key}");
            }
        }
    }

    #[test]
    fn discovery_requires_inputs_for_every_available_view() {
        let mut session = McpSession::default();
        for role in ["prover", "planner"] {
            session.auth.primary_role = Some(role.into());
            let knowledge = definition("search_knowledge", &session);
            assert_eq!(
                knowledge["inputSchema"]["required"],
                json!(["scope", "query"])
            );
            let work = definition("list_work", &session);
            let required = &work["inputSchema"]["required"];
            if role == "prover" {
                assert_eq!(required, &json!(["view", "task_id"]));
            } else {
                // A planner can list tasks or the dispatch queue without a task ID.
                assert_eq!(required, &json!(["view"]));
            }
        }
    }
}
