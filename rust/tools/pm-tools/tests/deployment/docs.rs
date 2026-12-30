/// #1032: operator docs must not instruct the Python Worker zipapp or the
/// pm-tools packager retired in #1014, except where a line marks it retired.
#[test]
fn docs_do_not_instruct_retired_worker_packaging() {
    let mut files = vec![
        root().join("README.md"),
        root().join("AGENTS.md"),
        root().join("CONTRIBUTING.md"),
    ];
    for entry in fs::read_dir(root().join("docs")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "md") {
            files.push(path);
        }
    }
    let retired = ["worker.pyz", "build-worker"];
    let markers = ["#1014", "retired", "退役"];
    let mut errors = Vec::new();
    for path in files.iter().filter(|p| p.exists()) {
        let text = fs::read_to_string(path).unwrap();
        for (i, line) in text.lines().enumerate() {
            if retired.iter().any(|r| line.contains(r)) && !markers.iter().any(|m| line.contains(m))
            {
                errors.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        errors.is_empty(),
        "retired Worker packaging still documented:\n{}",
        errors.join("\n")
    );
}

/// C-017: active docs must not instruct the retired PROOFMESH_FALLBACK_UPSTREAM proxy.
#[test]
fn no_ghost_fallback_upstream_in_active_docs() {
    let mut files = vec![root().join("README.md"), root().join("AGENTS.md")];
    for entry in fs::read_dir(root().join("docs")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.extension().is_some_and(|e| e == "md")
            && !name.starts_with("317-")
            && name != "493-python-inventory.md"
        {
            files.push(path);
        }
    }
    let mut hits = Vec::new();
    for path in files.iter().filter(|p| p.exists()) {
        let text = fs::read_to_string(path).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains("PROOFMESH_FALLBACK_UPSTREAM") {
                hits.push(format!("{}:{}: {}", path.display(), i + 1, line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "ghost PROOFMESH_FALLBACK_UPSTREAM still present in active docs:\n{}",
        hits.join("\n")
    );
}

/// C-022: active operator and agent guides must not instruct retired MCP tools.
#[test]
fn no_retired_mcp_tools_in_active_guides() {
    let retired_tools = [
        "validate_parity_promotion",
        "search_success_cases",
        "check_exploration",
        "search_toolkit_catalog",
        "get_allowed_import_signatures",
        "search_task_imports",
        "claim_next_exploration",
        "claim_exploration",
        "delegate_exploration",
        "list_exploration",
        "publish_exploration",
        "resume_exploration",
        "close_exploration",
        "read_exploration_context",
        "submit_exploration_candidate",
        "apply_exploration_candidate",
        "review_exploration_candidate",
        "guide_exploration_node",
        "resolve_exploration",
        "run_red_team_audit",
        "get_metacognition_report",
        "reflect_route",
    ];
    let active_guides = [
        root().join("docs/ROLE_GUIDES.md"),
        root().join("docs/STAGING_AGENT_TEST_GUIDES.md"),
        root().join("docs/OPERATIONS_AND_DEPLOYMENT.md"),
    ];
    let mut hits = Vec::new();
    for path in active_guides {
        let text = fs::read_to_string(&path).unwrap();
        for (i, line) in text.lines().enumerate() {
            for tool in retired_tools {
                if line.contains(tool) {
                    hits.push(format!(
                        "{}:{} mentions retired tool `{tool}`: {}",
                        path.display(),
                        i + 1,
                        line.trim()
                    ));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "retired MCP tools still instructed in active guides:\n{}",
        hits.join("\n")
    );
}
