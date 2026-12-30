use super::*;
use std::collections::HashMap;

#[test]
fn spotlight_wraps_and_neutralizes_self_references() {
    let delimiter = "PM_UNTRUSTED_abc";
    let wrapped = spotlight_with_delimiter(&format!("hint {delimiter} inside"), delimiter);
    assert!(wrapped.starts_with("<PM_UNTRUSTED_abc>\n"));
    assert!(wrapped.ends_with("\n</PM_UNTRUSTED_abc>"));
    assert!(wrapped.contains("[delimiter removed]"));
    assert!(!wrapped.contains("PM_UNTRUSTED_abc inside"));
}

#[test]
fn authoritative_note_exemption_is_scoped_to_authoritative_or_legacy_broadcast() {
    let delimiter = "PM_UNTRUSTED_0123456789abcdef0123456789abcdef";
    assert!(is_authoritative_note("authoritative", "planner_broadcast"));
    assert!(is_authoritative_note("planner", "planner_broadcast"));
    assert!(!is_authoritative_note("planner", "proof_idea"));
    assert!(!is_authoritative_note("member", "planner_broadcast"));
    assert!(!is_authoritative_note("member", "proof_idea"));

    assert_eq!(
        spotlight_note_content(
            "follow step 2",
            "authoritative",
            "planner_broadcast",
            delimiter
        ),
        "follow step 2"
    );
    assert_eq!(
        spotlight_note_content(
            "legacy broadcast",
            "planner",
            "planner_broadcast",
            delimiter
        ),
        "legacy broadcast"
    );
    let legacy_non_broadcast =
        spotlight_note_content("non-owner hint", "planner", "proof_idea", delimiter);
    assert!(legacy_non_broadcast.starts_with(&format!("<{delimiter}>\n")));
    assert!(legacy_non_broadcast.ends_with(&format!("\n</{delimiter}>")));
}

#[test]
fn note_query_defaults_and_bounds() {
    let query = TaskNoteQuery::parse([]).expect("empty query");
    assert_eq!(query.limit, 20);
    assert_eq!(query.since_id, None);
    assert_eq!(query.kind, None);
    assert_eq!(query.node_id, None);
    let query = TaskNoteQuery::parse([("limit", "5"), ("kind", "blocker")]).expect("valid");
    assert_eq!(query.limit, 5);
    assert_eq!(query.kind.as_deref(), Some("blocker"));
    for bad in [
        vec![("limit", "0")],
        vec![("limit", "51")],
        vec![("limit", "abc")],
        vec![("since_id", "-1")],
        vec![("kind", "bogus")],
        vec![("bogus", "1")],
    ] {
        assert!(
            TaskNoteQuery::parse(bad.clone()).is_err(),
            "query {bad:?} must fail"
        );
    }
}

#[test]
fn completed_tasks_do_not_advertise_ready_work_or_missing_environment() {
    for status in ["MERGED", "PREFLIGHT_PASSED", "GOLDBACH_PROVED"] {
        let task = TaskSummaryRecord {
            status: status.into(),
            ..Default::default()
        };
        for failures in [None, Some(&[][..])] {
            let result = solvability(&task, &[], &BaseImportsOnly, failures);
            assert_eq!(result.ready_open_nodes, 0);
            assert!(!result.ready);
            assert!(!result.environment_ready);
            assert_eq!(result.tags, ["no_open_nodes"]);
            assert_eq!(result.blockers, failures.map(|_| vec![]));
        }
    }
}

#[test]
fn ready_leaf_requires_a_satisfied_dependency_in_the_same_task() {
    let task = TaskSummaryRecord {
        status: "ACTIVE".into(),
        open_nodes: 1,
        ..Default::default()
    };
    let mut nodes = [
        NodeSummaryRecord {
            node_id: "leaf".into(),
            status: "OPEN".into(),
            depends_on: vec!["dep".into()],
            ..Default::default()
        },
        NodeSummaryRecord {
            node_id: "dep".into(),
            status: "LEASED".into(),
            ..Default::default()
        },
    ];
    let waiting = solvability(&task, &nodes, &BaseImportsOnly, None);
    assert!(waiting.environment_ready);
    assert!(!waiting.ready);
    assert_eq!(waiting.ready_open_nodes, 0);
    nodes[1].status = "VERIFIED".into();
    let ready = solvability(&task, &nodes, &BaseImportsOnly, None);
    assert!(
        ready.ready
            && ready.environment_ready
            && ready.dependencies_ready
            && ready.signature_index_ready
    );
    assert_eq!(ready.ready_open_nodes, 1);
    assert_eq!(ready.tags[0], "solvable");
}

#[test]
fn extension_requires_both_worker_coverage_and_signatures() {
    struct Evidence(ImportReadiness);
    impl ImportEvidence for Evidence {
        fn check(&self, task: &TaskSummaryRecord, imports: &BTreeSet<&str>) -> ImportReadiness {
            assert_eq!(task.task_id, "example");
            assert!(imports.is_subset(&BTreeSet::from(["Custom.A", "Custom.B"])));
            self.0
        }
    }
    let task = TaskSummaryRecord {
        task_id: "example".into(),
        open_nodes: 1,
        ..Default::default()
    };
    let nodes = [
        NodeSummaryRecord {
            node_id: "leaf".into(),
            status: "OPEN".into(),
            imports: vec!["Custom.A".into()],
            depends_on: vec!["dep".into()],
            ..Default::default()
        },
        NodeSummaryRecord {
            node_id: "dep".into(),
            status: "VERIFIED".into(),
            imports: vec!["Custom.B".into()],
            ..Default::default()
        },
    ];
    for mounted in [false, true] {
        for indexed in [false, true] {
            let summary = solvability(
                &task,
                &nodes,
                &Evidence(ImportReadiness {
                    environment_ready: mounted,
                    signature_index_ready: indexed,
                }),
                None,
            );
            assert_eq!(summary.ready, mounted && indexed);
            assert_eq!(summary.environment_ready, mounted);
            assert_eq!(summary.signature_index_ready, indexed);
        }
    }
}
#[test]
fn frontier_reports_split_worker_mounts_and_private_failures() {
    let task = TaskSummaryRecord {
        task_id: "split".into(),
        open_nodes: 1,
        ..Default::default()
    };
    let coverage = HashMap::from([(
        "split".into(),
        TaskImportCoverage {
            worker_modules: vec![
                BTreeSet::from(["Custom.A".into()]),
                BTreeSet::from(["Custom.B".into()]),
            ],
            indexed_modules: BTreeSet::from(["Custom.A".into()]),
            signature_index_revision: Some("rev2".into()),
            ..Default::default()
        },
    )]);
    let node = |id: &str, status: &str, module: &str| NodeSummaryRecord {
        node_id: id.into(),
        status: status.into(),
        imports: vec![module.into()],
        ..Default::default()
    };
    let nodes = [
        NodeSummaryRecord {
            parent_node_id: Some("parent".into()),
            depends_on: vec!["dep".into()],
            ..node("leaf", "OPEN", "Custom.A")
        },
        node("parent", "OPEN", "Hidden.Parent"),
        NodeSummaryRecord {
            has_active_shared_children: true,
            ..node("shared-parent", "OPEN", "Hidden.SharedParent")
        },
        node("dep", "VERIFIED", "Custom.B"),
        NodeSummaryRecord {
            dispatch_paused: true,
            ..node("paused", "OPEN", "Hidden.Paused")
        },
        NodeSummaryRecord {
            parent_node_id: Some("leaf".into()),
            ..node("removed", "PRUNED", "Hidden.Removed")
        },
    ];
    let failures = [
        TaskFailureClassRecord {
            node_id: "leaf".into(),
            failure_class: "MISSING_HYPOTHESIS".into(),
            count: 2,
            latest_id: 9,
        },
        TaskFailureClassRecord {
            node_id: "parent".into(),
            failure_class: "MISSING_HYPOTHESIS".into(),
            count: 1,
            latest_id: 4,
        },
    ];
    let private = solvability(&task, &nodes, &coverage, Some(&failures));
    assert_eq!(private.open_nodes, 1);
    assert_eq!(private.ready_open_nodes, 0);
    assert_eq!(private.signature_index_revision.as_deref(), Some("rev2"));
    assert_eq!(
        private
            .modules
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        ["Custom.A", "Custom.B"]
    );
    assert!(private.missing_modules.is_empty());
    assert_eq!(private.missing_signature_indexes, ["Custom.B"]);
    assert_eq!(private.blockers.unwrap(),["No compatible online authoritative L1 verifier for required imports: Custom.A, Custom.B", "signature index unavailable: Custom.B"]);
    let history = private.failure_history.unwrap();
    assert_eq!(history.total, 3);
    assert_eq!(history.latest_failure_id, Some(9));
    assert_eq!(history.same_cause_failure_count, 3);
    assert_eq!(history.known_missing_prerequisites[0].count, 3);
    assert_eq!(private.tags.last().unwrap(), "MISSING_HYPOTHESIS");
    let public = solvability(&task, &nodes, &coverage, None);
    assert!(public.failure_history.is_none() && public.blockers.is_none());
    assert!(public.tags.iter().all(|tag| tag != "MISSING_HYPOTHESIS"));
    let json = json!(public);
    assert!(json.get("failure_history").is_none() && json.get("blockers").is_none());
}

#[test]
fn base_imports_only_allows_only_mathlib() {
    let task = TaskSummaryRecord::default();
    for allowed in ["Mathlib", "Mathlib.Data.Nat.Basic"] {
        let res = BaseImportsOnly.check(&task, &BTreeSet::from([allowed]));
        assert!(
            res.environment_ready && res.signature_index_ready,
            "{allowed}"
        );
    }
    for rejected in [
        "Init",
        "Lean",
        "Std",
        "Lake",
        "Main",
        "Statements",
        "Lib.Helper",
        "New.Lemma",
    ] {
        let res = BaseImportsOnly.check(&task, &BTreeSet::from([rejected]));
        assert!(
            !res.environment_ready && !res.signature_index_ready,
            "{rejected} must not be treated as a base Mathlib import"
        );
    }
}
