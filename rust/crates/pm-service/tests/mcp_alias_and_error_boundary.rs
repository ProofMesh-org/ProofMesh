//! MCP legacy-alias RBAC/idempotency parity and shared client-error boundary
//! regression suite (#876 / #881).

mod mcp_common;

use std::collections::BTreeSet;

use mcp_common::{lazy_pg_repo, NodeSeed, PgMcpFixture, TaskSeed};
use pm_data::PgRepositories;
use pm_domain::{project_client_error, ClientErrorKind, DomainError};
use pm_service::{
    auth::{AuthContext, VERIFIER_ROLES},
    mcp::{
        catalog::{
            is_admin_tool, is_canonical_tool, is_legacy_alias, is_planner_tool, is_prover_tool,
            ADMIN_TOOLS, CANONICAL_PLANNER_TOOLS, CANONICAL_PROVER_TOOLS, LEGACY_TOOL_ALIASES,
            PLANNER_TOOLS, PROVER_TOOLS,
        },
        McpConfig, McpOutcome, McpService, McpSession,
    },
};
use serde_json::{json, Value};

fn session_for(role: &str) -> McpSession {
    match role {
        "instance" => McpSession::from_auth(AuthContext {
            member_id: Some("Ada".into()),
            primary_role: Some("prover".into()),
            roles: ["prover".into()].into(),
            instance_enabled: Some(true),
            agent_id: Some("Ada:1".into()),
            ..Default::default()
        }),
        "host" => McpSession::from_auth(AuthContext {
            member_id: None,
            primary_role: Some("planner".into()),
            roles: ["planner".into()].into(),
            ..Default::default()
        }),
        _ => McpSession::from_auth(AuthContext {
            member_id: Some("Ada".into()),
            primary_role: Some(role.into()),
            roles: [role.into()].into(),
            ..Default::default()
        }),
    }
}

async fn call_tool(
    svc: &McpService<PgRepositories>,
    caller: &McpSession,
    name: &str,
    arguments: Value,
) -> Value {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": "parity",
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    });
    match svc.dispatch(caller, &msg, 1_700_000_100.0).await {
        McpOutcome::Reply(reply) => reply,
        McpOutcome::NotificationAccepted => panic!("unexpected notification for {name}"),
    }
}

fn tool_json(reply: &Value) -> Value {
    assert_eq!(
        reply["result"]["isError"], false,
        "expected tool success, got {reply}"
    );
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("tool content text");
    serde_json::from_str(text).expect("tool JSON text")
}

#[test]
fn legacy_alias_registry_covers_all_41_pure_legacy_tools_without_overlap() {
    assert_eq!(CANONICAL_PROVER_TOOLS.len(), 12);
    assert_eq!(CANONICAL_PLANNER_TOOLS.len(), 2);

    let canonical: BTreeSet<&str> = CANONICAL_PROVER_TOOLS
        .iter()
        .chain(CANONICAL_PLANNER_TOOLS.iter())
        .copied()
        .collect();
    assert_eq!(canonical.len(), 14);

    let expected_pure_legacy: BTreeSet<&str> = PROVER_TOOLS
        .iter()
        .chain(PLANNER_TOOLS.iter())
        .chain(ADMIN_TOOLS.iter())
        .copied()
        .filter(|name| !canonical.contains(name))
        .collect();
    assert_eq!(expected_pure_legacy.len(), 38);

    let mut registered = BTreeSet::new();
    for entry in LEGACY_TOOL_ALIASES {
        assert!(
            registered.insert(entry.legacy_name),
            "duplicate legacy alias registration: {}",
            entry.legacy_name
        );
        assert!(
            !is_canonical_tool(entry.legacy_name),
            "canonical tool must not appear in LEGACY_TOOL_ALIASES: {}",
            entry.legacy_name
        );
        assert!(
            is_legacy_alias(entry.legacy_name),
            "entry must be recognized by is_legacy_alias: {}",
            entry.legacy_name
        );
        assert!(!entry.canonical_replacement.trim().is_empty());
        assert!(!entry.known_callers.trim().is_empty());
        assert!(!entry.retirement_target.trim().is_empty());
        match entry.min_role {
            "admin" => assert!(is_admin_tool(entry.legacy_name), "{}", entry.legacy_name),
            "planner" => assert!(
                is_planner_tool(entry.legacy_name) && !is_admin_tool(entry.legacy_name),
                "{}",
                entry.legacy_name
            ),
            "prover" => assert!(
                is_prover_tool(entry.legacy_name) && !is_planner_tool(entry.legacy_name),
                "{}",
                entry.legacy_name
            ),
            other => panic!("unexpected min_role {other:?} for {}", entry.legacy_name),
        }
    }
    assert_eq!(registered, expected_pure_legacy);
}

#[tokio::test]
async fn every_legacy_alias_enforces_same_rbac_denials_as_canonical_without_escalation() {
    let svc = McpService::new(lazy_pg_repo(), McpConfig::default());

    // 1. All verifier roles are denied (-32003) on every canonical tool AND every
    //    legacy alias.
    for role in VERIFIER_ROLES {
        let caller = session_for(role);
        for name in CANONICAL_PROVER_TOOLS
            .iter()
            .chain(CANONICAL_PLANNER_TOOLS.iter())
            .copied()
            .chain(LEGACY_TOOL_ALIASES.iter().map(|a| a.legacy_name))
        {
            let reply = call_tool(&svc, &caller, name, json!({})).await;
            assert_eq!(
                reply["error"]["code"], -32003,
                "verifier role {role} must be denied on {name}: {reply}"
            );
        }
    }

    // 2. Every planner/admin-scoped canonical action and its exact legacy alias
    //    must deny prover and instance callers identically (-32003).
    let planner_pairs: &[(&str, Value, &str)] = &[
        ("list_work", json!({"view": "tasks"}), "list_tasks"),
        (
            "list_work",
            json!({"view": "dispatch_queue"}),
            "get_dispatch_queue",
        ),
        (
            "inspect_task",
            json!({"view": "summary", "task_id": "t1"}),
            "get_task_summary",
        ),
        (
            "inspect_task",
            json!({"view": "overview", "task_id": "t1"}),
            "get_task_overview",
        ),
        (
            "inspect_task",
            json!({"view": "merged", "task_id": "t1"}),
            "get_merged_proof",
        ),
        ("manage_task", json!({"action": "create"}), "create_task"),
        (
            "manage_task",
            json!({"action": "update_policy", "task_id": "t1"}),
            "update_task_policy",
        ),
        (
            "update_node",
            json!({"action": "guidance", "node_id": "n1"}),
            "set_node_guidance",
        ),
        (
            "update_node",
            json!({"action": "routing", "node_id": "n1"}),
            "set_node_routing",
        ),
        (
            "update_node",
            json!({"action": "dispatch", "node_ids": ["n1"], "paused": true}),
            "set_node_dispatch",
        ),
        (
            "update_node",
            json!({"action": "force_release", "node_id": "n1"}),
            "force_release_node",
        ),
        ("replan_node", json!({"action": "execute"}), "replan_node"),
    ];

    for role in ["prover", "instance"] {
        let caller = session_for(role);
        for (canonical, canonical_args, legacy) in planner_pairs {
            let c_reply = call_tool(&svc, &caller, canonical, canonical_args.clone()).await;
            let l_reply = call_tool(&svc, &caller, legacy, json!({})).await;
            assert_eq!(
                c_reply["error"]["code"], -32003,
                "{role} must be denied on canonical {canonical} {canonical_args}: {c_reply}"
            );
            assert_eq!(
                l_reply["error"]["code"], -32003,
                "{role} must be denied on legacy alias {legacy}: {l_reply}"
            );
        }

        // Standalone planner & admin aliases must also deny prover and instance.
        for alias in LEGACY_TOOL_ALIASES
            .iter()
            .filter(|a| matches!(a.min_role, "planner" | "admin"))
        {
            let reply = call_tool(&svc, &caller, alias.legacy_name, json!({})).await;
            assert_eq!(
                reply["error"]["code"], -32003,
                "{role} must be denied on privileged alias {}: {reply}",
                alias.legacy_name
            );
        }
    }

    // 3. Planner (non-admin) must be denied (-32003) on both Admin aliases.
    let planner = session_for("planner");
    for admin_alias in ADMIN_TOOLS {
        let reply = call_tool(&svc, &planner, admin_alias, json!({})).await;
        assert_eq!(
            reply["error"]["code"], -32003,
            "planner must be denied on admin alias {admin_alias}: {reply}"
        );
    }
}

#[tokio::test]
async fn legacy_aliases_match_canonical_execution_and_idempotency_in_postgres() {
    let Some(fx) = PgMcpFixture::new().await else {
        return;
    };
    fx.seed_task(TaskSeed {
        task_id: "t-parity".into(),
        ..Default::default()
    })
    .await;
    fx.seed_node(NodeSeed {
        node_id: "n-parity-1".into(),
        task_id: "t-parity".into(),
        statement: "True".into(),
        ..Default::default()
    })
    .await;
    let svc = McpService::new(fx.repo.clone(), McpConfig::default());
    let prover = session_for("prover");

    // 1. list_open_nodes vs list_work(view="open_nodes")
    let open_legacy = tool_json(
        &call_tool(
            &svc,
            &prover,
            "list_open_nodes",
            json!({"task_id": "t-parity"}),
        )
        .await,
    );
    let open_canon = tool_json(
        &call_tool(
            &svc,
            &prover,
            "list_work",
            json!({"view": "open_nodes", "task_id": "t-parity"}),
        )
        .await,
    );
    assert_eq!(open_legacy, open_canon);

    // 2. Claim via legacy claim_next_node -> then inspect & renew via both
    //    canonical manage_lease and legacy get_lease_status / renew_lease / list_active_leases.
    let claimed = tool_json(&call_tool(&svc, &prover, "claim_next_node", json!({})).await);
    let node_id = claimed["node_id"].as_str().unwrap().to_string();
    let lease_epoch = claimed["lease_epoch"].as_i64().unwrap();
    assert_eq!(node_id, "n-parity-1");

    let status_legacy = tool_json(
        &call_tool(
            &svc,
            &prover,
            "get_lease_status",
            json!({"node_id": node_id}),
        )
        .await,
    );
    let status_canon = tool_json(
        &call_tool(
            &svc,
            &prover,
            "manage_lease",
            json!({"action": "status", "node_id": node_id}),
        )
        .await,
    );
    assert_eq!(status_legacy, status_canon);

    let list_legacy = tool_json(&call_tool(&svc, &prover, "list_active_leases", json!({})).await);
    let list_canon =
        tool_json(&call_tool(&svc, &prover, "manage_lease", json!({"action": "list"})).await);
    assert_eq!(list_legacy, list_canon);

    let renew_legacy = tool_json(
        &call_tool(
            &svc,
            &prover,
            "renew_lease",
            json!({"node_id": node_id, "lease_epoch": lease_epoch}),
        )
        .await,
    );
    let renew_canon = tool_json(
        &call_tool(
            &svc,
            &prover,
            "manage_lease",
            json!({"action": "renew", "node_id": node_id, "lease_epoch": lease_epoch}),
        )
        .await,
    );
    assert_eq!(renew_legacy, renew_canon);
    assert_eq!(renew_legacy["lease_epoch"], lease_epoch);

    // 3. Delivery idempotency parity across legacy `verify_draft` and canonical
    //    `submit_proof(mode="draft")`: same (lease_epoch, submission_id, body)
    //    replays the exact same job_id; different body conflicts!
    let draft_args = json!({
        "node_id": node_id,
        "proof_body": "trivial",
        "lease_epoch": lease_epoch,
        "submission_id": "sub-alias-draft-1",
    });
    let via_legacy = tool_json(&call_tool(&svc, &prover, "verify_draft", draft_args.clone()).await);
    let mut canon_args = draft_args.clone();
    canon_args["mode"] = json!("draft");
    let via_canon = tool_json(&call_tool(&svc, &prover, "submit_proof", canon_args).await);
    assert_eq!(via_legacy["job_id"], via_canon["job_id"]);
    assert_eq!(via_legacy["operation"], "verify_draft");
    assert_eq!(via_canon["operation"], "verify_draft");

    let conflict_reply = call_tool(
        &svc,
        &prover,
        "submit_proof",
        json!({
            "mode": "draft",
            "node_id": node_id,
            "proof_body": "by trivial",
            "lease_epoch": lease_epoch,
            "submission_id": "sub-alias-draft-1",
        }),
    )
    .await;
    assert_eq!(
        conflict_reply["result"]["isError"], true,
        "different body with same submission_id must conflict: {conflict_reply}"
    );

    // 4. list_notes vs task_notes(action="list")
    let notes_legacy =
        tool_json(&call_tool(&svc, &prover, "list_notes", json!({"task_id": "t-parity"})).await);
    let notes_canon = tool_json(
        &call_tool(
            &svc,
            &prover,
            "task_notes",
            json!({"action": "list", "task_id": "t-parity"}),
        )
        .await,
    );
    assert_eq!(notes_legacy, notes_canon);

    fx.finish().await;
}

#[test]
fn shared_error_boundary_never_exposes_sql_credentials_or_paths() {
    let sensitive_cases = [
        DomainError::Internal("SELECT * FROM nodes WHERE secret = 'abc'".into()),
        DomainError::Conflict(
            "SQLSTATE 23505 duplicate key value violates unique constraint \"tasks_pkey\"".into(),
        ),
        DomainError::ServiceUnavailable(
            "cannot reach postgresql://proofmesh:pw123@10.0.0.1/pm".into(),
        ),
        DomainError::BadRequest("failed to read /var/lib/proofmesh/private.key".into()),
        DomainError::Forbidden("invalid Bearer pm_web_abcdef0123456789".into()),
        DomainError::NotFound("missing file D:\\secrets\\tokens.json".into()),
    ];
    for err in sensitive_cases {
        let proj = project_client_error(&err);
        assert!(proj.redacted_for_client, "must redact {err:?}");
        for forbidden in [
            "SELECT",
            "SQLSTATE",
            "duplicate key",
            "postgresql://",
            "pw123",
            "/var/lib",
            "pm_web_",
            "D:\\secrets",
        ] {
            assert!(
                !proj.client_message.contains(forbidden),
                "leaked {forbidden:?} in {:?}",
                proj.client_message
            );
        }
    }
    let clean = project_client_error(&DomainError::Conflict("stale lease".into()));
    assert_eq!(clean.kind, ClientErrorKind::Conflict);
    assert_eq!(clean.client_message, "stale lease");
    assert!(!clean.redacted_for_client);
}
