//! MCP tool catalog, canonical orthogonal discovery set (#876 / #975),
//! and role-based RBAC helpers aligned with `docs/INTERFACE_CONTRACT.md` §3.

/// Supported MCP protocol versions (newest first).
pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

pub const DECOMPOSITION_GUIDANCE: &str = "Before decomposing, inspect task failure history \
    (inspect_task view='failures') and search references via /api/v4/projects/{project}/knowledge \
    or search_knowledge(scope='lemmas'). \
    Treat papers as leads, never Lean axioms. Establish the mathematical route, test boundaries \
    and counterexamples, require strict Lean checks, and record difficulty and routing.\n\
    Reflector self-check before decompose_node (both modes, including shared children): \
    prove directly with submit_proof if possible. Never copy the parent, use bare True/False/⊤/⊥ \
    as children, or extend a same-shape chain past three nodes including its start. \
    On REFLECTOR_* rejection, stop retrying that split and report the blocker. \
    Renaming is not progress. This is a self-check, not a separate tool call.";

pub(super) const PLANNER_REFLECTOR: &str = "Planner: before assigning or replanning a split, \
    compare each child with the parent and ancestors. State what becomes easier, which assumptions \
    remain and how the children prove the parent. If progress is unclear, keep verified work, \
    record the gap and change strategy. Never execute replan_node just to clear a rejection.";

/// 13 canonical orthogonal MCP tools visible to Prover / Researcher / Instance
/// (and inherited by Planner / Admin). Shared tools (`list_work`, `inspect_task`,
/// `replan_node`) narrow their advertised schema and strictly enforce per-view /
/// per-action RBAC in `dispatch`.
pub const CANONICAL_PROVER_TOOLS: &[&str] = &[
    "claim_node",
    "manage_lease",
    "submit_proof",
    "get_verification_job",
    "decompose_node",
    "save_checkpoint",
    "report_failure",
    "search_knowledge",
    "list_work",
    "inspect_task",
    "task_notes",
    "notices",
    "replan_node",
];

/// 2 canonical orthogonal MCP tools visible exclusively to Planner and Admin.
/// Combined with `CANONICAL_PROVER_TOOLS`, Planner/Admin see 15 orthogonal tools.
pub const CANONICAL_PLANNER_TOOLS: &[&str] = &["manage_task", "update_node"];

/// Internal Prover handler names used after canonical MCP resolution.
/// (`docs/INTERFACE_CONTRACT.md` §3).
pub const INTERNAL_PROVER_TOOLS: &[&str] = &[
    "get_decomposition_guide",
    "list_global_notices",
    "acknowledge_global_notice",
    "propose_replan",
    "list_replan_proposals",
    "get_model_tiers",
    "report_presence",
    "post_note",
    "list_notes",
    "search_verified_lemmas",
    "list_failure_history",
    "list_open_nodes",
    "list_active_leases",
    "claim_next_node",
    "claim_node",
    "verify_draft",
    "submit_proof",
    "get_verification_job",
    "submit_skeleton",
    "submit_refinement",
    "save_checkpoint",
    "report_failure",
    "release_after_submit",
    "renew_lease",
    "request_preemption",
    "execute_preemption",
    "get_lease_status",
];

/// Internal Planner handler names used after canonical MCP resolution.
/// (`docs/INTERFACE_CONTRACT.md` §3).
pub const INTERNAL_PLANNER_TOOLS: &[&str] = &[
    "review_replan_proposal",
    "set_node_dispatch",
    "resolve_failure_aggregate",
    "set_node_routing",
    "get_cluster_verifiers",
    "get_dispatch_queue",
    "update_task_policy",
    "get_task_summary",
    "list_tasks",
    "get_task_overview",
    "create_task",
    "review_count_counterexample",
    "replan_node",
    "force_release_node",
    "set_node_guidance",
    "get_merged_proof",
    "get_leaderboard",
    "get_task_credits",
];

/// Internal Admin handler names used after canonical MCP resolution.
/// (`docs/INTERFACE_CONTRACT.md` §3).
pub const INTERNAL_ADMIN_TOOLS: &[&str] = &["publish_global_notice", "revoke_global_notice"];

pub const FAILURE_CLASSES: &[&str] = &[
    "STATEMENT_FALSE",
    "HYPOTHESIS_WEAK",
    "MISSING_HYPOTHESIS",
    "MISSING_MATHLIB_LEMMA",
    "TACTIC_TIMEOUT",
    "OOM_BLOWUP",
    "LOCAL_STUCK",
];

pub const NOTE_KINDS: &[&str] = &[
    "mathlib_tip",
    "proof_idea",
    "blocker",
    "question",
    "planner_broadcast",
];

pub fn is_canonical_tool(name: &str) -> bool {
    CANONICAL_PROVER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_canonical_planner_tool(name: &str) -> bool {
    CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_known_tool(name: &str) -> bool {
    is_canonical_tool(name)
}

pub fn is_prover_tool(name: &str) -> bool {
    INTERNAL_PROVER_TOOLS.contains(&name)
}

pub fn is_planner_tool(name: &str) -> bool {
    INTERNAL_PLANNER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_admin_tool(name: &str) -> bool {
    INTERNAL_ADMIN_TOOLS.contains(&name)
}

/// Check whether `role` is allowed to invoke a resolved internal handler.
pub fn can_call_tool(role: &str, name: &str) -> bool {
    if matches!(role, "verifier" | "trusted_verifier" | "draft_verifier") {
        return false;
    }
    if INTERNAL_ADMIN_TOOLS.contains(&name) {
        return role == "admin";
    }
    if INTERNAL_PLANNER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name) {
        return matches!(role, "planner" | "admin");
    }
    INTERNAL_PROVER_TOOLS.contains(&name) || CANONICAL_PROVER_TOOLS.contains(&name)
}

/// Compute visible canonical orthogonal MCP tool names for `tools/list`.
pub fn tools_for_role(
    role: &str,
    _allow_agent_approve_replan: bool,
    _can_create_tasks: bool,
) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = CANONICAL_PROVER_TOOLS.to_vec();
    if matches!(role, "planner" | "admin") {
        names.extend_from_slice(CANONICAL_PLANNER_TOOLS);
    }
    names
}
