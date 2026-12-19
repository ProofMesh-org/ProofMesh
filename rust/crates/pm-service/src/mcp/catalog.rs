//! MCP tool catalog and role-based visibility pruning
//! aligned with `docs/INTERFACE_CONTRACT.md` §3.

/// Supported MCP protocol versions (newest first).
pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

pub const DECOMPOSITION_GUIDANCE: &str = "Before decomposing, call get_decomposition_guide. \
    Check task failure history and search_toolkit_catalog for relevant references. \
    Treat papers as leads, never Lean axioms. Establish the mathematical route, test boundaries \
    and counterexamples, require strict Lean checks, and record difficulty and routing.";

/// 27 Prover MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const PROVER_TOOLS: &[&str] = &[
    "get_decomposition_guide",
    "list_global_notices",
    "acknowledge_global_notice",
    "propose_replan",
    "list_replan_proposals",
    "get_model_tiers",
    "report_presence",
    "post_note",
    "list_notes",
    "get_allowed_import_signatures",
    "search_task_imports",
    "search_toolkit_catalog",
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
    "renew_lease",
    "get_lease_status",
];

/// 18 Planner MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const PLANNER_TOOLS: &[&str] = &[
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

/// 2 Admin MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const ADMIN_TOOLS: &[&str] = &["publish_global_notice", "revoke_global_notice"];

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

pub fn is_known_tool(name: &str) -> bool {
    PROVER_TOOLS.contains(&name) || PLANNER_TOOLS.contains(&name) || ADMIN_TOOLS.contains(&name)
}

pub fn is_prover_tool(name: &str) -> bool {
    PROVER_TOOLS.contains(&name)
}

pub fn is_planner_tool(name: &str) -> bool {
    PLANNER_TOOLS.contains(&name)
}

pub fn is_admin_tool(name: &str) -> bool {
    ADMIN_TOOLS.contains(&name)
}

/// Compute visible MCP tool names for a caller role.
pub fn tools_for_role(
    role: &str,
    allow_agent_approve_replan: bool,
    can_create_tasks: bool,
) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = PROVER_TOOLS.to_vec();
    if role == "admin" {
        names.extend_from_slice(ADMIN_TOOLS);
    }
    if matches!(role, "planner" | "admin") {
        names.extend_from_slice(PLANNER_TOOLS);
    }
    if !can_create_tasks && !matches!(role, "planner" | "admin") {
        names.retain(|n| *n != "create_task");
    }
    if !allow_agent_approve_replan && !matches!(role, "planner" | "admin") {
        names.retain(|n| *n != "review_replan_proposal");
    }
    names
}
