use super::*;
use crate::workbench::ImportReadiness;

#[test]
fn query_defaults_and_valid_values() {
    let query = DispatchQuery::parse(None, vec![], None, None, None).expect("defaults");
    assert_eq!(query.model_family, "unknown");
    assert_eq!(query.limit, 50);
    assert!(!query.ready_only);
    assert!(query.required_tags.is_empty());

    let query = DispatchQuery::parse(
        Some("  GPT "),
        vec![],
        Some("10"),
        Some("gpt-4o"),
        Some("TRUE"),
    )
    .expect("valid");
    assert_eq!(query.model_family, "gpt");
    assert_eq!(query.limit, 10);
    assert!(query.ready_only);
}

#[test]
fn query_rejects_bad_values_with_retired_messages() {
    for (args, message) in [
        (
            (None, vec![], None, None, Some("yes")),
            "ready_only must be true or false",
        ),
        (
            (None, vec![], Some("abc"), None, None),
            "limit must be a positive integer",
        ),
        (
            (None, vec![], Some("0"), None, None),
            "limit must be a positive integer",
        ),
        (
            (None, vec![" ".into()], None, None, None),
            "required_tags must contain non-empty strings",
        ),
        (
            (None, vec![], None, Some("bad id!"), None),
            "invalid model_id",
        ),
        (
            (Some("bad family!"), vec![], None, None, None),
            "invalid model_family",
        ),
    ] {
        let error =
            DispatchQuery::parse(args.0, args.1, args.2, args.3, args.4).expect_err("must fail");
        assert!(
            format!("{error:?}").contains(message),
            "{error:?} must contain {message}"
        );
    }
}

#[test]
fn family_inference_matches_the_retired_rules() {
    assert_eq!(infer_model_family("gpt-4o", "unknown").unwrap(), "gpt");
    assert_eq!(infer_model_family("o3-mini", "unknown").unwrap(), "gpt");
    assert_eq!(infer_model_family("o4", "unknown").unwrap(), "gpt");
    assert_eq!(
        infer_model_family("org/claude-3", "unknown").unwrap(),
        "claude"
    );
    assert_eq!(infer_model_family("llama-3.1", "unknown").unwrap(), "llama");
    assert_eq!(
        infer_model_family("deepseek-r1", "unknown").unwrap(),
        "deepseek"
    );
    assert_eq!(
        infer_model_family("mystery-x", "unknown").unwrap(),
        "unknown"
    );
    // An explicit family passes the charset check and returns verbatim.
    assert_eq!(infer_model_family("anything", "gpt").unwrap(), "gpt");
    assert!(infer_model_family("anything", "bad family!").is_err());
    assert!(infer_model_family("anything", "").is_err());
    // A boundary is required: "gptx" is not the gpt family.
    assert_eq!(infer_model_family("gptx", "unknown").unwrap(), "unknown");
}

#[test]
fn tier_distance_uses_preferred_tier_first() {
    assert_eq!(tier_distance("C", "normal", None), 1);
    assert_eq!(tier_distance("S", "chore", None), 3);
    assert_eq!(tier_distance("B", "normal", Some("S")), 2);
    assert_eq!(tier_distance("U", "hard", None), 3);
}

#[test]
fn tier_blocks_follow_the_retired_scopes() {
    let holes = BTreeSet::from(["hole-1".to_string()]);
    // Minimum tier blocks every caller below it (queue path: no takeover).
    assert_eq!(
        claim_tier_block(Some("S"), 1, "normal", "B", "n", &holes),
        Some("minimum")
    );
    assert_eq!(claim_tier_block(None, 9, "normal", "A", "n", &holes), None);
    // Skeleton-only tiers: version 1 and inside the hole set only.
    assert_eq!(
        claim_tier_block(None, 2, "normal", "C", "hole-1", &holes),
        Some("skeleton")
    );
    assert_eq!(
        claim_tier_block(None, 1, "normal", "C", "other", &holes),
        Some("skeleton")
    );
    assert_eq!(
        claim_tier_block(None, 1, "hard", "C", "hole-1", &holes),
        Some("hard_skeleton")
    );
    assert_eq!(
        claim_tier_block(None, 1, "normal", "C", "hole-1", &holes),
        None
    );
    // U behaves like C for the skeleton scope.
    assert_eq!(
        claim_tier_block(None, 2, "normal", "U", "hole-1", &holes),
        Some("skeleton")
    );
}

fn parts(override_with: impl FnOnce(&mut RankParts)) -> RankParts {
    let mut parts = RankParts {
        gateway_created: false,
        preferred_match: false,
        solvability_ready: false,
        deps_ready: false,
        tier_distance: 0,
        priority: 10,
        has_checkpoint: false,
        unblock_count: 0,
        fair_share_load: 0.0,
        diversity_rank: 1,
        seq: 1,
    };
    override_with(&mut parts);
    parts
}

#[test]
fn ranking_order_matches_the_retired_tuple() {
    // gateway_created ascending: non-gateway tasks sort first.
    let a = parts(|p| p.gateway_created = false);
    let b = parts(|p| p.gateway_created = true);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // preferred match sorts first.
    let a = parts(|p| p.preferred_match = true);
    let b = parts(|_| {});
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // solvability ready and deps ready sort first.
    let a = parts(|p| p.solvability_ready = true);
    let b = parts(|_| {});
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    let a = parts(|p| p.deps_ready = true);
    let b = parts(|_| {});
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // smaller tier distance first.
    let a = parts(|p| p.tier_distance = 0);
    let b = parts(|p| p.tier_distance = 2);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // higher priority first.
    let a = parts(|p| p.priority = 20);
    let b = parts(|p| p.priority = 5);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // checkpoint sorts first.
    let a = parts(|p| p.has_checkpoint = true);
    let b = parts(|_| {});
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // more unblocks first.
    let a = parts(|p| p.unblock_count = 3);
    let b = parts(|p| p.unblock_count = 0);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // lighter load first.
    let a = parts(|p| p.fair_share_load = 0.5);
    let b = parts(|p| p.fair_share_load = 2.0);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // higher diversity first.
    let a = parts(|p| p.diversity_rank = 2);
    let b = parts(|p| p.diversity_rank = 0);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
    // lower seq first.
    let a = parts(|p| p.seq = 1);
    let b = parts(|p| p.seq = 9);
    assert_eq!(rank_less(&a, &b), Ordering::Less);
}

struct FakeEvidence {
    environment_ready: bool,
}
impl ImportEvidence for FakeEvidence {
    fn check(
        &self,
        _task: &pm_domain::TaskSummaryRecord,
        _imports: &BTreeSet<&str>,
    ) -> ImportReadiness {
        ImportReadiness {
            environment_ready: self.environment_ready,
            signature_index_ready: true,
        }
    }
    fn environment_blocker(
        &self,
        _task: &pm_domain::TaskSummaryRecord,
        _imports: &BTreeSet<&str>,
    ) -> String {
        "no compatible online authoritative L1 verifier".to_string()
    }
}

fn node(id: &str, status: &str, seq: i64) -> DispatchNodeRow {
    DispatchNodeRow {
        seq,
        node_id: id.into(),
        status: status.into(),
        difficulty: "normal".into(),
        version: 1,
        ..Default::default()
    }
}

#[test]
fn blocked_dependency_does_not_hide_a_cycle() {
    let mut leaf = node("leaf", "VERIFIED", 1);
    leaf.has_assembly_body = true;
    let mut cycle = node("cycle", "OPEN", 2);
    cycle.depends_on = vec!["blocked".into(), "cycle".into()];
    assert!(assemblable_set(&[leaf, cycle, node("blocked", "OPEN", 3)]).is_empty());
}

#[test]
fn deep_dependencies_and_shared_children_are_checked() {
    let mut nodes: Vec<_> = (0..10000)
        .map(|i| {
            let mut n = node(&format!("n{i}"), "VERIFIED", i);
            n.has_assembly_body = true;
            if i < 9999 {
                n.depends_on.push(format!("n{}", i + 1));
            }
            n
        })
        .collect();
    let mut root = node("root", "DECOMPOSED", 10000);
    root.has_assembly_body = true;
    root.shared_children.push("n0".into());
    nodes.push(root);
    assert_eq!(assemblable_set(&nodes).len(), nodes.len());
    nodes[9999].has_assembly_body = false;
    assert!(assemblable_set(&nodes).is_empty());
}

fn bundle(task_id: &str, nodes: Vec<DispatchNodeRow>, gateway: bool) -> DispatchTaskBundle {
    DispatchTaskBundle {
        task: DispatchTaskRow {
            task_id: task_id.into(),
            module_name: "Main".into(),
            priority: 10,
            gateway_created: gateway,
            ..Default::default()
        },
        nodes,
        failures: Vec::new(),
        cache_families: Vec::new(),
        holes: Vec::new(),
    }
}

fn query(limit: &str, ready_only: &str) -> DispatchQuery {
    DispatchQuery::parse(None, vec![], Some(limit), None, Some(ready_only)).expect("valid query")
}

#[test]
fn queue_carries_the_retired_envelope_and_ranks_by_seq() {
    let bundles = [bundle(
        "T-1",
        vec![node("n-2", "OPEN", 2), node("n-1", "OPEN", 1)],
        false,
    )];
    let evidence = FakeEvidence {
        environment_ready: true,
    };
    let tiers = TierConfig::default();
    let payload = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "false"),
        &evidence,
        &tiers,
        "lean",
    );
    assert_eq!(payload["backend"], "lean");
    assert_eq!(payload["caller_tier"], "B");
    let queue = payload["queue"].as_array().expect("queue array");
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0]["node_id"], "n-1");
    let active = payload["active_tasks"].as_array().expect("active array");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["task_id"], "T-1");
    for key in [
        "paused_count",
        "unavailable_nodes",
        "blocked_by_min_tier",
        "blocked_by_skeleton_scope",
        "blocked_by_hard_skeleton",
    ] {
        assert!(payload.get(key).is_some(), "{key} missing");
    }
}

#[test]
fn gateway_tasks_sort_after_ordinary_ones() {
    let bundles = [
        bundle("T-gw", vec![node("g", "OPEN", 1)], true),
        bundle("T-plain", vec![node("p", "OPEN", 1)], false),
    ];
    let evidence = FakeEvidence {
        environment_ready: true,
    };
    let tiers = TierConfig::default();
    let payload = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "false"),
        &evidence,
        &tiers,
        "lean",
    );
    let queue = payload["queue"].as_array().expect("queue array");
    assert_eq!(queue[0]["task_id"], "T-plain");
    assert_eq!(queue[1]["task_id"], "T-gw");
}

#[test]
fn unavailable_nodes_capture_environment_gaps() {
    let bundles = [bundle("T-1", vec![node("n", "OPEN", 1)], false)];
    let evidence = FakeEvidence {
        environment_ready: false,
    };
    let tiers = TierConfig::default();
    let payload = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "false"),
        &evidence,
        &tiers,
        "lean",
    );
    assert_eq!(payload["queue"].as_array().expect("queue").len(), 0);
    assert_eq!(
        payload["unavailable_nodes"]["n"],
        "no compatible online authoritative L1 verifier"
    );
}

#[test]
fn shared_children_exclude_the_parent_from_ready_dispatch() {
    let mut parent = node("parent", "OPEN", 1);
    parent.shared_children.push("child".into());
    let bundles = [bundle(
        "shared",
        vec![parent, node("child", "OPEN", 2)],
        false,
    )];
    let evidence = FakeEvidence {
        environment_ready: true,
    };
    let ready = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "true"),
        &evidence,
        &TierConfig::default(),
        "lean",
    );
    let queue = ready["queue"].as_array().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["node_id"], "child");
    assert_eq!(
        ready["active_tasks"][0]["solvability"]["ready_open_nodes"],
        1
    );
}

#[test]
fn ready_only_filters_unready_nodes() {
    let bundles = [bundle(
        "T-1",
        vec![
            node("dep", "OPEN", 1),
            DispatchNodeRow {
                node_id: "leaf".into(),
                status: "OPEN".into(),
                depends_on: vec!["dep".into()],
                difficulty: "normal".into(),
                version: 1,
                seq: 2,
                ..Default::default()
            },
        ],
        false,
    )];
    let evidence = FakeEvidence {
        environment_ready: true,
    };
    let tiers = TierConfig::default();
    let ready = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "true"),
        &evidence,
        &tiers,
        "lean",
    );
    // The leaf's dependency is still OPEN: only the ready dep leaf queues.
    assert_eq!(ready["queue"].as_array().expect("queue").len(), 1);
    assert_eq!(ready["queue"][0]["node_id"], "dep");
    let all = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "false"),
        &evidence,
        &tiers,
        "lean",
    );
    assert_eq!(all["queue"].as_array().expect("queue").len(), 2);
}

#[test]
fn min_tier_blocks_are_counted_not_queued() {
    let bundles = [bundle(
        "T-1",
        vec![DispatchNodeRow {
            min_tier: Some("S".into()),
            ..node("n", "OPEN", 1)
        }],
        false,
    )];
    let evidence = FakeEvidence {
        environment_ready: true,
    };
    let tiers = TierConfig::default();
    let payload = build_dispatch_queue(
        &bundles,
        "B",
        &query("50", "false"),
        &evidence,
        &tiers,
        "lean",
    );
    assert_eq!(payload["blocked_by_min_tier"], 1);
    assert_eq!(payload["queue"].as_array().expect("queue").len(), 0);
}

#[test]
fn absent_inventory_keeps_extensions_unconfirmed_but_available_for_default_claims() {
    let mut leaf = node("extension", "OPEN", 1);
    leaf.imports = vec!["Custom.Lemmas".into()];
    let bundles = [bundle("demo", vec![leaf], false)];
    let tiers = TierConfig::default();
    let evidence = crate::workbench::BaseImportsOnly;
    let default = query("50", "false");
    let preview = build_dispatch_queue(&bundles, "B", &default, &evidence, &tiers, "lean");
    assert_eq!(preview["queue"][0]["solvability_ready"], false);
    assert_eq!(
        claim_candidates(&bundles, "B", &default, &evidence, &tiers)[0].node_id,
        "extension"
    );
    assert!(claim_candidates(&bundles, "B", &query("50", "true"), &evidence, &tiers).is_empty());
}
