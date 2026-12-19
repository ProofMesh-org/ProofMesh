use pm_domain::research_reuse::{
    reactivation_suggestion, toolkit_changes_from_e4_snapshot_history,
    toolkit_changes_from_e4_snapshots, ReactivationStore, ResearchRouteToolUse, ToolkitChangeEvent,
    ToolkitChangeKind,
};
use serde_json::Value;

const ENTRY: &str = "VaughanHeathBrownKitCore";
const MODULE: &str = "GoldbachCircleToolkit.VaughanHeathBrownKitCore";
const IDENTITY: &str = "GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_identity";
const FINITE_SUM: &str = "GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_finite_sum";
const FINITE_SUM_V2: &str = "GoldbachCircleToolkit.VaughanHeathBrownKitCore.vaughan_finite_sum_v2";

#[test]
fn e4_change_reaches_routes_pinned_before_an_unrelated_source_update() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../contracts/e3/e4-reactivation-contract.json"
    ))
    .unwrap();
    let old = &fixture["updated_snapshot"];
    let mut unchanged = old.clone();
    unchanged["sources"]["toolkit"]["revision"] = "fixture-rev-3".into();
    let mut replaced = fixture["previous_snapshot"].clone();
    replaced["sources"]["toolkit"]["revision"] = "fixture-rev-4".into();
    let mut retracted = fixture["retracted_snapshot"].clone();
    retracted["sources"]["toolkit"]["revision"] = "fixture-rev-4".into();
    for (next, kind) in [
        (&retracted, ToolkitChangeKind::Retracted),
        (&replaced, ToolkitChangeKind::Updated),
    ] {
        let direct = toolkit_changes_from_e4_snapshots(old, next, "toolkit").unwrap();
        let events = toolkit_changes_from_e4_snapshot_history(
            &[old, &unchanged, &unchanged],
            next,
            "toolkit",
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], direct[0]);
        assert_eq!(events[0].change, kind);
        assert_eq!(events[1].from_revision, "fixture-rev-3");
        assert_ne!(events[0].event_id, events[1].event_id);
        let mut pinned = route("older-pin");
        pinned.revision = "fixture-rev-2".into();
        pinned.declarations = vec![FINITE_SUM_V2.into()];
        let routes = [pinned];
        assert!(reactivation_suggestion(&events[0], &routes).is_some());
        assert!(reactivation_suggestion(&events[1], &routes).is_none());
    }

    let events = toolkit_changes_from_e4_snapshot_history(
        &[old, &fixture["retracted_snapshot"], &unchanged],
        &retracted,
        "toolkit",
    )
    .unwrap();
    assert_eq!(
        events.len(),
        1,
        "do not cross a removal followed by re-addition"
    );
    assert_eq!(events[0].from_revision, "fixture-rev-3");
}

fn route(id: &str) -> ResearchRouteToolUse {
    ResearchRouteToolUse {
        project_id: "project-e3".into(),
        task_id: "task-e3".into(),
        target_version: 7,
        route_id: id.into(),
        entry_id: ENTRY.into(),
        module: MODULE.into(),
        revision: "rev-old".into(),
        scopes: vec!["all_finite".into()],
        declarations: vec![IDENTITY.into()],
        evidence_ref: format!("route-evidence:{id}"),
    }
}

fn update() -> ToolkitChangeEvent {
    ToolkitChangeEvent {
        event_id: "toolkit-event-1".into(),
        entry_id: ENTRY.into(),
        module: MODULE.into(),
        change: ToolkitChangeKind::Updated,
        from_revision: "rev-old".into(),
        to_revision: Some("rev-new".into()),
        affected_scopes: vec!["all_finite".into()],
        changed_declarations: vec![IDENTITY.into(), FINITE_SUM.into()],
    }
}

fn retract() -> ToolkitChangeEvent {
    ToolkitChangeEvent {
        event_id: "toolkit-retract-1".into(),
        entry_id: ENTRY.into(),
        module: MODULE.into(),
        change: ToolkitChangeKind::Retracted,
        from_revision: "rev-old".into(),
        to_revision: None,
        affected_scopes: vec!["all_finite".into()],
        changed_declarations: Vec::new(),
    }
}

#[test]
fn update_selects_only_matching_revision_and_scope() {
    let mut second = route("route-2");
    second.declarations = vec![FINITE_SUM.into()];
    let mut wrong_revision = route("route-wrong-revision");
    wrong_revision.revision = "rev-other".into();
    let mut wrong_scope = route("route-wrong-scope");
    wrong_scope.scopes = vec!["fixed_shift".into()];
    let mut wrong_module = route("route-wrong-module");
    wrong_module.module = "GoldbachCircleToolkit.AnotherKit".into();
    let mut wrong_declaration = route("route-wrong-declaration");
    wrong_declaration.declarations = vec!["Other.theorem".into()];
    let mut duplicate = route("route-1");
    duplicate.evidence_ref = "route-evidence:should-not-replace-first".into();

    let routes = vec![
        route("route-1"),
        second,
        wrong_revision,
        wrong_scope,
        wrong_module,
        wrong_declaration,
        duplicate,
    ];
    let suggestion = reactivation_suggestion(&update(), &routes).expect("matching routes exist");

    assert_eq!(suggestion.schema_version, 1);
    assert_eq!(suggestion.event_id, "toolkit-event-1");
    assert_eq!(suggestion.change, ToolkitChangeKind::Updated);
    assert_eq!(suggestion.from_revision, "rev-old");
    assert_eq!(suggestion.to_revision.as_deref(), Some("rev-new"));
    assert_eq!(suggestion.reason, "toolkit_updated");
    assert!(suggestion.requires_revalidation);
    assert_eq!(suggestion.affected_routes.len(), 2);
    assert_eq!(suggestion.affected_routes[0].route_id, "route-1");
    assert_eq!(
        suggestion.affected_routes[0].matched_declarations,
        vec![IDENTITY.to_string()]
    );
    assert_eq!(suggestion.affected_routes[0].pinned_revision, "rev-old");
    assert_eq!(
        suggestion.affected_routes[0].evidence_ref,
        "route-evidence:route-1"
    );
    assert_eq!(suggestion.affected_routes[1].route_id, "route-2");
    assert_eq!(
        suggestion.affected_routes[1].matched_declarations,
        vec![FINITE_SUM.to_string()]
    );
}

#[test]
fn version_scope_and_declaration_mismatches_do_not_trigger() {
    let mut wrong_revision = route("route-1");
    wrong_revision.revision = "rev-new".into();
    assert!(reactivation_suggestion(&update(), &[wrong_revision]).is_none());

    let mut wrong_scope = route("route-1");
    wrong_scope.scopes = vec!["fixed_shift".into()];
    assert!(reactivation_suggestion(&update(), &[wrong_scope]).is_none());

    let mut wrong_declaration = route("route-1");
    wrong_declaration.declarations = vec!["Other.theorem".into()];
    assert!(reactivation_suggestion(&update(), &[wrong_declaration]).is_none());

    let mut event = update();
    event.affected_scopes.clear();
    assert!(reactivation_suggestion(&event, &[route("route-1")]).is_none());
}

#[test]
fn module_wide_change_matches_scope_without_declaration_filter() {
    let mut event = update();
    event.changed_declarations.clear();
    let mut route = route("route-1");
    route.declarations.clear();
    let suggestion = reactivation_suggestion(&event, &[route])
        .expect("module-wide change still selects the route");
    assert!(suggestion.affected_routes[0]
        .matched_declarations
        .is_empty());
}

#[test]
fn retraction_locates_affected_routes_without_a_replacement_revision() {
    let mut second = route("route-2");
    second.declarations = vec!["Other.theorem".into()];
    let mut wrong_revision = route("route-wrong-revision");
    wrong_revision.revision = "rev-other".into();
    let mut wrong_scope = route("route-wrong-scope");
    wrong_scope.scopes = vec!["fixed_shift".into()];

    let suggestion = reactivation_suggestion(
        &retract(),
        &[route("route-1"), second, wrong_revision, wrong_scope],
    )
    .expect("retraction has affected routes");
    assert_eq!(suggestion.change, ToolkitChangeKind::Retracted);
    assert_eq!(suggestion.to_revision, None);
    assert_eq!(suggestion.reason, "toolkit_retracted");
    assert!(suggestion.requires_revalidation);
    assert_eq!(suggestion.affected_routes.len(), 2);
    assert_eq!(suggestion.affected_routes[0].route_id, "route-1");
    assert_eq!(suggestion.affected_routes[1].route_id, "route-2");
}

#[test]
fn repeated_event_delivery_adds_only_one_suggestion() {
    let routes = [route("route-1")];
    let first = reactivation_suggestion(&update(), &routes).expect("first delivery is actionable");
    let again = reactivation_suggestion(&update(), &routes).expect("same event remains actionable");
    assert_eq!(first.suggestion_id, again.suggestion_id);

    let mut store = ReactivationStore::default();
    assert!(store.accept_event(&update(), &routes));
    assert_eq!(store.len(), 1);
    assert!(!store.accept_event(&update(), &routes));
    assert_eq!(store.len(), 1);
    assert_eq!(
        store
            .get(&first.suggestion_id)
            .map(|item| item.event_id.as_str()),
        Some("toolkit-event-1")
    );

    let encoded = serde_json::to_string(&store).expect("serialize dedupe view");
    let decoded: ReactivationStore =
        serde_json::from_str(&encoded).expect("deserialize dedupe view");
    assert_eq!(decoded, store);
}

#[test]
fn malformed_version_transitions_are_ignored() {
    let mut update_without_target = update();
    update_without_target.to_revision = None;
    assert!(reactivation_suggestion(&update_without_target, &[route("route-1")]).is_none());

    let mut no_op_update = update();
    no_op_update.to_revision = Some("rev-old".into());
    assert!(reactivation_suggestion(&no_op_update, &[route("route-1")]).is_none());

    let mut retract_with_target = retract();
    retract_with_target.to_revision = Some("rev-new".into());
    assert!(reactivation_suggestion(&retract_with_target, &[route("route-1")]).is_none());
}

#[test]
fn same_route_id_in_different_scopes_is_not_collapsed() {
    let mut other_project = route("route-1");
    other_project.project_id = "project-other".into();
    let mut other_task = route("route-1");
    other_task.task_id = "task-other".into();
    let mut other_version = route("route-1");
    other_version.target_version = 8;

    let suggestion = reactivation_suggestion(
        &update(),
        &[route("route-1"), other_project, other_task, other_version],
    )
    .expect("all four route scopes match");
    assert_eq!(suggestion.affected_routes.len(), 4);
    let mut scopes = suggestion
        .affected_routes
        .iter()
        .map(|item| {
            (
                item.project_id.clone(),
                item.task_id.clone(),
                item.target_version,
            )
        })
        .collect::<Vec<_>>();
    scopes.sort();
    assert_eq!(
        scopes,
        vec![
            ("project-e3".into(), "task-e3".into(), 7),
            ("project-e3".into(), "task-e3".into(), 8),
            ("project-e3".into(), "task-other".into(), 7),
            ("project-other".into(), "task-e3".into(), 7),
        ]
    );
}

#[test]
fn e4_snapshot_contract_projects_update_retraction_and_idempotency() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../contracts/e3/e4-reactivation-contract.json"
    ))
    .expect("valid contract fixture");
    let previous = &fixture["previous_snapshot"];
    let updated = &fixture["updated_snapshot"];
    let retracted = &fixture["retracted_snapshot"];
    let routes: Vec<ResearchRouteToolUse> =
        serde_json::from_value(fixture["routes"].clone()).expect("fixture routes");
    let routes_for_retract: Vec<ResearchRouteToolUse> =
        serde_json::from_value(fixture["routes_for_retract"].clone())
            .expect("fixture retract routes");

    let events = toolkit_changes_from_e4_snapshots(previous, updated, "toolkit")
        .expect("project the E4-shaped update snapshot");
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event.change, ToolkitChangeKind::Updated);
    assert_eq!(event.entry_id, "VaughanHeathBrownKitCore");
    assert_eq!(event.from_revision, "fixture-rev-1");
    assert_eq!(event.to_revision.as_deref(), Some("fixture-rev-2"));
    assert_eq!(event.affected_scopes, vec!["all_finite".to_string()]);
    assert_eq!(
        event.changed_declarations,
        vec![FINITE_SUM.to_string(), FINITE_SUM_V2.to_string()]
    );

    let suggestion = reactivation_suggestion(event, &routes).expect("update affects old routes");
    let affected = suggestion
        .affected_routes
        .iter()
        .map(|item| {
            (
                item.project_id.as_str(),
                item.task_id.as_str(),
                item.target_version,
                item.route_id.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        affected,
        vec![
            ("project-a", "task-a", 7, "route-shared"),
            ("project-b", "task-b", 9, "route-shared"),
        ]
    );

    let repeated = toolkit_changes_from_e4_snapshots(previous, updated, "toolkit")
        .expect("same snapshot pair replays");
    assert_eq!(events, repeated);
    let mut store = ReactivationStore::default();
    assert!(store.accept_event(event, &routes));
    assert!(!store.accept_event(&repeated[0], &routes));
    assert_eq!(store.len(), 1);

    let retraction_events = toolkit_changes_from_e4_snapshots(updated, retracted, "toolkit")
        .expect("project the E4-shaped withdrawal snapshot");
    assert_eq!(retraction_events.len(), 1);
    let retraction = &retraction_events[0];
    assert_eq!(retraction.change, ToolkitChangeKind::Retracted);
    assert_eq!(retraction.from_revision, "fixture-rev-2");
    assert_eq!(retraction.to_revision, None);
    let suggestion = reactivation_suggestion(retraction, &routes_for_retract)
        .expect("retraction affects routes pinned to the withdrawn revision");
    assert_eq!(suggestion.affected_routes.len(), 1);
    assert_eq!(suggestion.affected_routes[0].route_id, "route-retract");
    assert_eq!(
        suggestion.affected_routes[0].evidence_ref,
        "route-evidence:retract"
    );
}

#[test]
fn e4_change_reaches_routes_pinned_before_unrelated_updates_in_oldest_first_order() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../contracts/e3/e4-reactivation-contract.json"
    ))
    .unwrap();
    let v1 = &fixture["updated_snapshot"]; // fixture-rev-2
    let mut v2 = v1.clone();
    v2["sources"]["toolkit"]["revision"] = "fixture-rev-3".into();
    let mut v3 = v1.clone();
    v3["sources"]["toolkit"]["revision"] = "fixture-rev-4".into();
    let mut replaced = fixture["previous_snapshot"].clone();
    replaced["sources"]["toolkit"]["revision"] = "fixture-rev-5".into();
    let mut retracted = fixture["retracted_snapshot"].clone();
    retracted["sources"]["toolkit"]["revision"] = "fixture-rev-5".into();

    for (next, kind) in [
        (&retracted, ToolkitChangeKind::Retracted),
        (&replaced, ToolkitChangeKind::Updated),
    ] {
        let direct = toolkit_changes_from_e4_snapshots(v1, next, "toolkit").unwrap();
        let events =
            toolkit_changes_from_e4_snapshot_history(&[v1, &v2, &v2, &v3], next, "toolkit")
                .unwrap();
        let revs: Vec<&str> = events.iter().map(|e| e.from_revision.as_str()).collect();
        assert_eq!(
            revs,
            vec!["fixture-rev-2", "fixture-rev-3", "fixture-rev-4"]
        );
        assert_eq!(events[0], direct[0]);
        assert!(events.iter().all(|e| e.change == kind));
        let mut pinned = route("older-pin");
        pinned.revision = "fixture-rev-2".into();
        pinned.declarations = if kind == ToolkitChangeKind::Retracted {
            Vec::new()
        } else {
            vec![FINITE_SUM_V2.into()]
        };
        assert!(reactivation_suggestion(&events[0], &[pinned.clone()]).is_some());
        assert!(reactivation_suggestion(&events[2], &[pinned]).is_none());
    }

    // Do not cross a removal followed by re-addition.
    let gap_events = toolkit_changes_from_e4_snapshot_history(
        &[v1, &fixture["retracted_snapshot"], &v3],
        &retracted,
        "toolkit",
    )
    .unwrap();
    assert_eq!(gap_events.len(), 1);
    assert_eq!(gap_events[0].from_revision, "fixture-rev-4");
}

#[test]
fn e4_rejects_sample_unavailable_bad_hash_and_merges_sharded_store_deliveries() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../contracts/e3/e4-reactivation-contract.json"
    ))
    .unwrap();
    let prev = &fixture["updated_snapshot"];
    let mut sample_next = fixture["retracted_snapshot"].clone();
    sample_next["sources"]["toolkit"]["state"] = "sample".into();
    sample_next["sources"]["toolkit"]["sample"] = true.into();
    assert!(toolkit_changes_from_e4_snapshots(prev, &sample_next, "toolkit").is_err());

    let mut unavail_next = fixture["retracted_snapshot"].clone();
    unavail_next["sources"]["toolkit"]["state"] = "unavailable".into();
    assert!(toolkit_changes_from_e4_snapshots(prev, &unavail_next, "toolkit").is_err());

    let mut bad_hash = fixture["retracted_snapshot"].clone();
    bad_hash["index_sha256"] = "0".repeat(64).into();
    assert!(toolkit_changes_from_e4_snapshots(prev, &bad_hash, "toolkit").is_err());

    let mut same_rev_retract = fixture["retracted_snapshot"].clone();
    same_rev_retract["sources"]["toolkit"]["revision"] = "fixture-rev-2".into();
    assert!(toolkit_changes_from_e4_snapshots(prev, &same_rev_retract, "toolkit").is_err());

    // Sharded delivery for the same event_id merges affected routes.
    let mut store = ReactivationStore::default();
    assert!(store.accept_event(&update(), &[route("route-1")]));
    assert!(store.accept_event(&update(), &[route("route-2")]));
    assert!(!store.accept_event(&update(), &[route("route-2")]));
    assert_eq!(store.len(), 1);
    let saved = store.suggestions().next().unwrap();
    assert_eq!(saved.affected_routes.len(), 2);
}

#[test]
fn changed_scope_rechecks_retained_symbol_even_when_another_is_added() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../contracts/e3/e4-reactivation-contract.json"
    ))
    .unwrap();
    let mut route: ResearchRouteToolUse =
        serde_json::from_value(fixture["routes"][0].clone()).unwrap();
    route.declarations = vec![fixture["previous_symbols"][0].as_str().unwrap().into()];
    let mut next = fixture["updated_snapshot"].clone();
    let kit = &mut next["contents"]["fp-vaughan-v2"];
    kit["symbols"] = fixture["previous_symbols"].clone();
    kit["symbols"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!("extra_lemma"));
    let check = |next: &Value| {
        let events =
            toolkit_changes_from_e4_snapshots(&fixture["previous_snapshot"], next, "toolkit")
                .unwrap();
        reactivation_suggestion(&events[0], std::slice::from_ref(&route)).is_some()
    };
    assert!(!check(&next));
    next["contents"]["fp-vaughan-v2"]["applicable_shift_regimes"] =
        serde_json::json!(["fixed_shift"]);
    assert!(check(&next));
}
