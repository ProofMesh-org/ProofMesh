//! MCP tool catalog, role-based visibility pruning, and per-tool Rust/Python routing
//! strictly aligned with `docs/INTERFACE_CONTRACT.md` §3 and `proofmesh/rpc.py`.

use std::collections::BTreeSet;

/// Supported MCP protocol versions (newest first).
pub const MCP_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

pub const DECOMPOSITION_GUIDANCE: &str = "Before decomposing, call get_decomposition_guide \
    and check_route_barriers (351-entry frontier failure ledger) to avoid known dead ends. \
    Call search_toolkit_catalog (with only_importable=true for Lean imports and Schema v2 \
    filters: family_id/parity_class/shift_regime/representation_kind) for relevant kits and \
    route barriers. Planners must call validate_parity_promotion before promoting parity \
    research routes. Use a barrier ID to find related literature when available. Treat papers \
    as leads, never Lean axioms. Establish the mathematical route, test boundaries and \
    counterexamples, require strict Lean checks, and record difficulty and routing.";

/// 29 Prover MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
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
    "search_success_cases",
    "check_route_barriers",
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

/// 22 Planner MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const PLANNER_TOOLS: &[&str] = &[
    "run_red_team_audit",
    "get_metacognition_report",
    "reflect_route",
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
    "validate_parity_promotion",
];

/// 10 Research/Exploration MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const RESEARCH_TOOLS: &[&str] = &[
    "list_exploration",
    "claim_next_exploration",
    "claim_exploration",
    "read_exploration_context",
    "guide_exploration_node",
    "renew_exploration",
    "publish_exploration",
    "check_exploration",
    "submit_exploration_candidate",
    "apply_exploration_candidate",
];

/// 5 Research-Planner MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const RESEARCH_PLANNER_TOOLS: &[&str] = &[
    "resume_exploration",
    "close_exploration",
    "delegate_exploration",
    "review_exploration_candidate",
    "resolve_exploration",
];

/// 8 Scoped research tools = `RESEARCH_TOOLS \ {claim_exploration, claim_next_exploration}`.
pub const SCOPED_RESEARCH_TOOLS: &[&str] = &[
    "list_exploration",
    "read_exploration_context",
    "guide_exploration_node",
    "renew_exploration",
    "publish_exploration",
    "check_exploration",
    "submit_exploration_candidate",
    "apply_exploration_candidate",
];

/// 2 Admin MCP tools (`docs/INTERFACE_CONTRACT.md` §3).
pub const ADMIN_TOOLS: &[&str] = &["publish_global_notice", "revoke_global_notice"];

/// Cold/analytical domains strictly forbidden from Phase 3 Rust rewrite (#312 / #348):
/// ALWAYS transparently routed to Python Host Fallback.
pub const COLD_FALLBACK_TOOLS: &[&str] = &[
    "reflect_route",
    "run_red_team_audit",
    "get_metacognition_report",
    "list_exploration",
    "claim_next_exploration",
    "claim_exploration",
    "read_exploration_context",
    "guide_exploration_node",
    "renew_exploration",
    "publish_exploration",
    "check_exploration",
    "submit_exploration_candidate",
    "apply_exploration_candidate",
    "resume_exploration",
    "close_exploration",
    "delegate_exploration",
    "review_exploration_candidate",
    "resolve_exploration",
];

/// 48 high-frequency Phase 3 & Phase 4 read/proof/collaboration tools natively
/// executed by Rust `McpService`.
///
/// NOTE: `submit_skeleton` and `submit_refinement` intentionally remain routed to
/// `McpToolRoute::FallbackPython` by default until Lean L1 glue verification, static
/// guards, and axiom auditing are wired upstream of `NodeWriteRepository::commit_decomposition`.
/// The native commit primitives remain testable via explicit `McpRoutingPolicy::new(...)` opt-in.
pub const DEFAULT_NATIVE_RUST_TOOLS: &[&str] = &[
    "get_decomposition_guide",
    "get_model_tiers",
    "list_failure_history",
    "list_global_notices",
    "acknowledge_global_notice",
    "publish_global_notice",
    "revoke_global_notice",
    "propose_replan",
    "list_replan_proposals",
    "review_replan_proposal",
    "claim_node",
    "claim_next_node",
    "renew_lease",
    "get_lease_status",
    "list_open_nodes",
    "list_active_leases",
    "save_checkpoint",
    "report_failure",
    "verify_draft",
    "submit_proof",
    "get_verification_job",
    "post_note",
    "list_notes",
    "report_presence",
    "get_task_overview",
    "get_allowed_import_signatures",
    "search_task_imports",
    "search_toolkit_catalog",
    "search_success_cases",
    "check_route_barriers",
    "validate_parity_promotion",
    "search_verified_lemmas",
    "list_tasks",
    "get_task_summary",
    "get_merged_proof",
    "get_leaderboard",
    "get_task_credits",
    "get_dispatch_queue",
    "get_cluster_verifiers",
    "create_task",
    "update_task_policy",
    "set_node_guidance",
    "set_node_routing",
    "set_node_dispatch",
    "force_release_node",
    "resolve_failure_aggregate",
    "replan_node",
    "review_count_counterexample",
];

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

/// Exploration tool visibility mode for `tools/list`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExplorationDiscovery {
    #[default]
    Disabled,
    Inbox,
    Resolve,
    Enabled,
}

/// Per-tool routing target for `POST /mcp` `tools/call`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpToolRoute {
    NativeRust,
    FallbackPython,
}

/// Configurable per-tool routing table enforcing the `#348` cold-domain fallback red line.
#[derive(Debug, Clone)]
pub struct McpRoutingPolicy {
    native_tools: BTreeSet<String>,
}

impl Default for McpRoutingPolicy {
    fn default() -> Self {
        Self::new(DEFAULT_NATIVE_RUST_TOOLS.iter().copied())
    }
}

impl McpRoutingPolicy {
    pub fn new<'a>(tools: impl IntoIterator<Item = &'a str>) -> Self {
        let native_tools = tools
            .into_iter()
            .filter(|name| !is_cold_fallback_tool(name))
            .map(str::to_string)
            .collect();
        Self { native_tools }
    }

    /// Disable all native tools (instant one-switch rollback to Python Host).
    pub fn fallback_all() -> Self {
        Self {
            native_tools: BTreeSet::new(),
        }
    }

    pub fn route(&self, tool_name: &str) -> McpToolRoute {
        if is_cold_fallback_tool(tool_name) {
            return McpToolRoute::FallbackPython;
        }
        if self.native_tools.contains(tool_name) {
            McpToolRoute::NativeRust
        } else {
            McpToolRoute::FallbackPython
        }
    }
}

pub fn is_known_tool(name: &str) -> bool {
    PROVER_TOOLS.contains(&name)
        || PLANNER_TOOLS.contains(&name)
        || RESEARCH_TOOLS.contains(&name)
        || RESEARCH_PLANNER_TOOLS.contains(&name)
        || ADMIN_TOOLS.contains(&name)
}

pub fn is_cold_fallback_tool(name: &str) -> bool {
    COLD_FALLBACK_TOOLS.contains(&name)
}

pub fn is_prover_tool(name: &str) -> bool {
    PROVER_TOOLS.contains(&name)
}

pub fn is_planner_tool(name: &str) -> bool {
    PLANNER_TOOLS.contains(&name) || RESEARCH_PLANNER_TOOLS.contains(&name)
}

pub fn is_admin_tool(name: &str) -> bool {
    ADMIN_TOOLS.contains(&name)
}

pub fn is_scoped_research_tool(name: &str) -> bool {
    SCOPED_RESEARCH_TOOLS.contains(&name)
}

/// Compute visible MCP tool names for a caller role aligned with `proofmesh/rpc.py::tools_for_role`.
pub fn tools_for_role(
    role: &str,
    allow_agent_approve_replan: bool,
    exploration: ExplorationDiscovery,
    can_create_tasks: bool,
) -> Vec<&'static str> {
    if role == "research_handoff" {
        return vec!["list_exploration", "publish_exploration"];
    }
    if role == "research_session" {
        let mut scoped: Vec<&'static str> = SCOPED_RESEARCH_TOOLS.to_vec();
        scoped.push("get_decomposition_guide");
        scoped.sort_unstable();
        return scoped;
    }

    let mut names: Vec<&'static str> = PROVER_TOOLS.to_vec();
    if role == "admin" {
        names.extend_from_slice(ADMIN_TOOLS);
    }
    if matches!(role, "planner" | "admin") {
        names.extend_from_slice(PLANNER_TOOLS);
    }
    match exploration {
        ExplorationDiscovery::Disabled => {}
        ExplorationDiscovery::Inbox => names.push("list_exploration"),
        ExplorationDiscovery::Resolve => {
            names.push("list_exploration");
            names.push("resolve_exploration");
        }
        ExplorationDiscovery::Enabled => {
            names.extend_from_slice(RESEARCH_TOOLS);
            if matches!(role, "planner" | "admin") {
                names.extend_from_slice(RESEARCH_PLANNER_TOOLS);
            }
        }
    }
    if !can_create_tasks && !matches!(role, "planner" | "admin") {
        names.retain(|n| *n != "create_task");
    }
    if !allow_agent_approve_replan && !matches!(role, "planner" | "admin") {
        names.retain(|n| *n != "review_replan_proposal");
    }
    names
}
