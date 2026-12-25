//! MCP discovery contracts for the 15 canonical orthogonal tools (#876 / #975).
//! Keep descriptions, required keys, and properties together. Never advertise
//! an unknown tool as a zero-argument function.

use super::catalog::{FAILURE_CLASSES, NOTE_KINDS};
use super::skeleton::{MAX_PROOF_BYTES, MAX_SKELETON_BYTES};
use super::{McpSession, MAX_COMPILER_OBSERVATION_BYTES, MAX_QUERY_BYTES, MAX_TOKEN_COUNT};
use pm_domain::{DISPATCH_PAUSE_CATEGORIES, MODEL_TIERS, NODE_DIFFICULTIES};
use serde_json::{json, Value};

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
    let (description, required, mut properties) = contract(name, is_planner);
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

fn contract(name: &str, is_planner: bool) -> Contract {
    match name {
        "claim_node" => (
            "Lease a specific node (when node_id is provided) or auto-claim the next eligible open node (when node_id is omitted). To check for an existing draft or note before claiming, see has_checkpoint in list_work(view='open_nodes'). Auto-claim intersects task_id and task_ids, requires every required_tags entry, skips exclude_task_ids, and optionally filters by ready_only. preferred_task_id is a soft preference. If model_id is omitted, the claim uses U tier. C/U claims require a version-1, non-hard hole from a higher-tier skeleton receipt. Only planners can force a takeover or override lease duration.",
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
            "Manage proof node leases: renew a lease (action='renew', requires node_id), inspect a node's lease status (action='status', requires node_id), or list the authenticated member's active leases (action='list'; supply member_id only for an unbound host session).",
            &["action"],
            json!({
                "action":{"type":"string","enum":["renew","status","list"]},
                "node_id":nonempty(), "agent_id":nonempty(), "lease_epoch":epoch(),
                "lease_ttl_seconds":lease_duration(), "member_id":nonempty(),
            }),
        ),
        "submit_proof" => (
            "Submit a final proof (mode='final', default) or queue a draft check without finalizing (mode='draft'). Token counts require mode='final'. Poll get_verification_job for the result.",
            &["node_id","proof_body"],
            json!({
                "mode":{"type":"string","enum":["final","draft"],"default":"final"},
                "node_id":nonempty(), "proof_body":proof(), "helpers":helpers(),
                "imports":modules(), "agent_id":nonempty(), "lease_epoch":epoch(),
                "submission_id":submission_id(),
            }),
        ),
        "get_verification_job" => (
            "Read verification status. Pass job_id alone to read a job by ID (pending jobs may be polled and settled), or pass operation, node_id, lease_epoch and submission_id (optional agent_id matching the original submission, never with job_id) for a strictly read-only query by original submission key without resending the proof. operation is the internal stored operation name, not the tool/mode label: submit_proof(mode='final' or omitted/default) -> submit_proof; submit_proof(mode='draft') or legacy alias verify_draft -> verify_draft; decompose_node(mode='refinement') or legacy submit_refinement -> submit_refinement; decompose_node(mode='skeleton') or legacy submit_skeleton -> submit_skeleton. Lookup status is one of not_found, queued, running, succeeded, failed; succeeded returns child_node_ids created by that request and job_id when a job row exists. queued only means Host has not recorded an external request ID yet (external execution may already have started; aborted reservations can later read not_found). Judge outcome by top-level status and child_node_ids; result is only the matching receipt or job evidence payload.",
            &[],
            json!({
                "job_id":nonempty(),
                "operation":{
                    "type":"string",
                    "enum":["submit_refinement","submit_skeleton","submit_proof","verify_draft"],
                    "description":"Internal stored operation name, not the canonical tool name. Mapping from the original submission: submit_proof with mode omitted/null/'final' (default) -> 'submit_proof'; submit_proof(mode='draft') or legacy tool alias verify_draft -> 'verify_draft'; decompose_node(mode='refinement') or legacy tool alias submit_refinement -> 'submit_refinement'; decompose_node(mode='skeleton') or legacy tool alias submit_skeleton -> 'submit_skeleton'. A draft check must be queried with 'verify_draft' (querying it as 'submit_proof' is a valid enum value but returns not_found)."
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
            "List open proof nodes and handoff information for a known task. Without a task ID, use claim_node with model_id and harness and omit node_id to auto-claim.",
            &["view","task_id"],
            json!({
                "view":{"type":"string","enum":["open_nodes"]},
                "task_id":nonempty(),
                "limit":{"type":"integer","minimum":1,"maximum":200,"description":"Request a page of open nodes. Omit for all open nodes."},
                "after_node_id":open_nodes_cursor(),
            }),
        ),
        "inspect_task" if is_planner => (
            "Inspect a task: counts and node page or single node (view='summary'), graph/progress/failures/replans overview (view='overview'), merge status and merged source (view='merged'), or retained failure evidence (view='failures'; limit 1–50).",
            &["view","task_id"],
            json!({
                "view":{"type":"string","enum":["summary","overview","merged","failures"]},
                "task_id":bounded(512), "node_id":entity_id(),
                "limit":{"type":"integer","minimum":1,"maximum":200,"default":50},
                "offset":{"type":"integer","minimum":0,"default":0},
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
        "manage_task" => (
            "Create a proof task with a frozen root statement and dispatch policy (action='create'; requires module_name, frozen_statement) or update task priority, tags, planners or dispatch policy (action='update_policy'; requires task_id; use expected_tags only with tags).",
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
                "tags":tags(), "expected_tags":strings(),
                "dispatch_enabled":{"type":"boolean"},
            }),
        ),
        "update_node" => (
            "Planner node control: replace/clear guidance (action='guidance', requires node_id), set difficulty/model tiers (action='routing', requires node_id; empty tier clears override), pause/resume dispatch for 1–50 nodes (action='dispatch', requires node_ids and paused), or force-release a lease preserving checkpoint (action='force_release', requires node_id).",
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
            }),
        ),
        "replan_node" if is_planner => {
            let mut child = child_spec();
            child["properties"]["hypothesis_changes"] = strings();
            child["properties"]["planner_guidance"] = json!({"type":"string","maxLength":4096});
            (
                "Replan workflow: propose replacement glue and rationale (action='propose'), list a task's replan proposals (action='list'), or execute a planner replan to reopen a node and prune descendants (action='execute', default when action is omitted; requires node_id). Before execution, apply the Reflector self-check and identify the new mathematical step. Do not prune to bypass a rejection.",
                &[],
                json!({
                    "action":{"type":"string","enum":["propose","list","execute"],"default":"execute"},
                    "node_id":nonempty(), "target_node_id":nonempty(),
                    "task_id":nonempty(),
                    "status":{"type":"string","enum":["PENDING","APPROVED","REJECTED","SUPERSEDED"]},
                    "new_statement":nonempty(),
                    "child_specs":{"type":"array","maxItems":8,"items":child},
                    "glue_proof":proof(), "proof_body":proof(), "rationale":bounded(1024),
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
