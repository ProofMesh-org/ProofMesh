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

/// 24 legacy Prover MCP tools kept callable as 1-release aliases in `tools/call`
/// (`docs/INTERFACE_CONTRACT.md` §3).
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

/// 18 legacy Planner MCP tools kept callable as 1-release aliases in `tools/call`
/// (`docs/INTERFACE_CONTRACT.md` §3).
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

/// 2 legacy Admin MCP tools kept callable as 1-release aliases in `tools/call`
/// (`docs/INTERFACE_CONTRACT.md` §3).
pub const ADMIN_TOOLS: &[&str] = &["publish_global_notice", "revoke_global_notice"];

/// Registration record for a 1-release compatibility MCP alias (#876 / #881).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyToolAlias {
    /// Deprecated MCP tool name accepted in `tools/call` but hidden from `tools/list`.
    pub legacy_name: &'static str,
    /// Canonical orthogonal MCP action or replacement endpoint/mechanism.
    pub canonical_replacement: &'static str,
    /// Minimum role permitted to invoke this alias (`"prover"`, `"planner"`, or `"admin"`).
    pub min_role: &'static str,
    /// Known callers tracked before retirement.
    pub known_callers: &'static str,
    /// Target retirement milestone once callers finish migrating.
    pub retirement_target: &'static str,
}

/// Complete registry of all 38 pure legacy MCP tool aliases kept callable for
/// one compatibility release (`docs/INTERFACE_CONTRACT.md` §3.2).
pub const LEGACY_TOOL_ALIASES: &[LegacyToolAlias] = &[
    // --- Prover aliases mapped to canonical orthogonal tools (16) ---
    LegacyToolAlias {
        legacy_name: "claim_next_node",
        canonical_replacement: "claim_node (omit node_id)",
        min_role: "prover",
        known_callers: "proofmesh-client, e2e_participant.py, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "renew_lease",
        canonical_replacement: "manage_lease(action=\"renew\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_lease_status",
        canonical_replacement: "manage_lease(action=\"status\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_active_leases",
        canonical_replacement: "manage_lease(action=\"list\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "verify_draft",
        canonical_replacement: "submit_proof(mode=\"draft\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "submit_skeleton",
        canonical_replacement: "decompose_node(mode=\"skeleton\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "submit_refinement",
        canonical_replacement: "decompose_node(mode=\"refinement\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "search_verified_lemmas",
        canonical_replacement: "search_knowledge(scope=\"lemmas\")",
        min_role: "prover",
        known_callers: "legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_open_nodes",
        canonical_replacement: "list_work(view=\"open_nodes\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_failure_history",
        canonical_replacement: "inspect_task(view=\"failures\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_notes",
        canonical_replacement: "task_notes(action=\"list\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "post_note",
        canonical_replacement: "task_notes(action=\"post\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_global_notices",
        canonical_replacement: "notices(action=\"list\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "acknowledge_global_notice",
        canonical_replacement: "notices(action=\"ack\")",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "propose_replan",
        canonical_replacement: "replan_node(action=\"propose\")",
        min_role: "prover",
        known_callers: "legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "list_replan_proposals",
        canonical_replacement: "replan_node(action=\"list\")",
        min_role: "prover",
        known_callers: "legacy Prover/Planner agents",
        retirement_target: "v4.1",
    },
    // --- Standalone legacy Prover tools replaced by protocol/HTTP (3) ---
    LegacyToolAlias {
        legacy_name: "get_decomposition_guide",
        canonical_replacement: "MCP initialize.instructions",
        min_role: "prover",
        known_callers: "legacy Prover prompts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "report_presence",
        canonical_replacement: "claim_node(model_id, harness)",
        min_role: "prover",
        known_callers: "proofmesh-client, legacy Prover agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_model_tiers",
        canonical_replacement: "HTTP GET /api/models/tiers",
        min_role: "prover",
        known_callers: "legacy Prover/Planner scripts",
        retirement_target: "v4.1",
    },
    // --- Planner aliases mapped to canonical orthogonal tools (11) ---
    LegacyToolAlias {
        legacy_name: "list_tasks",
        canonical_replacement: "list_work(view=\"tasks\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_dispatch_queue",
        canonical_replacement: "list_work(view=\"dispatch_queue\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_task_summary",
        canonical_replacement: "inspect_task(view=\"summary\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_task_overview",
        canonical_replacement: "inspect_task(view=\"overview\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_merged_proof",
        canonical_replacement: "inspect_task(view=\"merged\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "create_task",
        canonical_replacement: "manage_task(action=\"create\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "update_task_policy",
        canonical_replacement: "manage_task(action=\"update_policy\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "set_node_guidance",
        canonical_replacement: "update_node(action=\"guidance\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "set_node_routing",
        canonical_replacement: "update_node(action=\"routing\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "set_node_dispatch",
        canonical_replacement: "update_node(action=\"dispatch\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "force_release_node",
        canonical_replacement: "update_node(action=\"force_release\")",
        min_role: "planner",
        known_callers: "legacy Planner agents",
        retirement_target: "v4.1",
    },
    // --- Standalone legacy Planner tools replaced by Web Console / HTTP (6) ---
    LegacyToolAlias {
        legacy_name: "review_replan_proposal",
        canonical_replacement: "Web Console / HTTP replan review",
        min_role: "planner",
        known_callers: "legacy Planner scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "resolve_failure_aggregate",
        canonical_replacement: "Web Console failure management",
        min_role: "planner",
        known_callers: "legacy Planner scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_cluster_verifiers",
        canonical_replacement: "HTTP GET /api/cluster/live",
        min_role: "planner",
        known_callers: "legacy Planner ops scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "review_count_counterexample",
        canonical_replacement:
            "HTTP POST /api/tasks/{task_id}/nodes/{node_id}/review-count-counterexample",
        min_role: "planner",
        known_callers: "legacy Planner scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_leaderboard",
        canonical_replacement: "HTTP GET /api/leaderboard",
        min_role: "planner",
        known_callers: "legacy Planner scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "get_task_credits",
        canonical_replacement: "HTTP GET /api/tasks/{task_id}/credits",
        min_role: "planner",
        known_callers: "legacy Planner scripts",
        retirement_target: "v4.1",
    },
    // --- Standalone legacy Admin tools replaced by HTTP admin-control (2) ---
    LegacyToolAlias {
        legacy_name: "publish_global_notice",
        canonical_replacement: "HTTP POST /api/admin/notices",
        min_role: "admin",
        known_callers: "legacy Admin ops scripts",
        retirement_target: "v4.1",
    },
    LegacyToolAlias {
        legacy_name: "revoke_global_notice",
        canonical_replacement: "HTTP POST /api/admin/notices/revoke",
        min_role: "admin",
        known_callers: "legacy Admin ops scripts",
        retirement_target: "v4.1",
    },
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

pub fn is_canonical_tool(name: &str) -> bool {
    CANONICAL_PROVER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_canonical_planner_tool(name: &str) -> bool {
    CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_legacy_alias(name: &str) -> bool {
    !is_canonical_tool(name)
        && (PROVER_TOOLS.contains(&name)
            || PLANNER_TOOLS.contains(&name)
            || ADMIN_TOOLS.contains(&name))
}

pub fn is_known_tool(name: &str) -> bool {
    is_canonical_tool(name)
        || PROVER_TOOLS.contains(&name)
        || PLANNER_TOOLS.contains(&name)
        || ADMIN_TOOLS.contains(&name)
}

pub fn is_prover_tool(name: &str) -> bool {
    PROVER_TOOLS.contains(&name)
}

pub fn is_planner_tool(name: &str) -> bool {
    PLANNER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name)
}

pub fn is_admin_tool(name: &str) -> bool {
    ADMIN_TOOLS.contains(&name)
}

/// Check whether `role` is allowed to invoke a resolved underlying native tool
/// (or a non-shared canonical tool name).
pub fn can_call_tool(role: &str, name: &str) -> bool {
    if matches!(role, "verifier" | "trusted_verifier" | "draft_verifier") {
        return false;
    }
    if ADMIN_TOOLS.contains(&name) {
        return role == "admin";
    }
    if PLANNER_TOOLS.contains(&name) || CANONICAL_PLANNER_TOOLS.contains(&name) {
        return matches!(role, "planner" | "admin");
    }
    PROVER_TOOLS.contains(&name) || CANONICAL_PROVER_TOOLS.contains(&name)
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
