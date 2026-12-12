use pm_domain::gateway_catalogue::{merge, DeskSnapshot, MergeError};
use pm_domain::{GoldbachCatalogue, GoldbachCatalogueEntry};
use serde_json::{json, Value};

const REV: &str = "0123456789abcdef0123456789abcdef01234567";

fn desk<'a>(manifest: &'a Value, registry: &'a Value, active: &'a [Value]) -> DeskSnapshot<'a> {
    DeskSnapshot {
        problem: "goldbach",
        manifest,
        registry,
        active,
        available: Some(active.len()),
    }
}

fn host(ids: &[&str]) -> GoldbachCatalogue {
    ids.iter()
        .map(|id| {
            let entry = GoldbachCatalogueEntry::from_task(format!("root-{id}"), true, 10, vec![]);
            (id.to_string(), entry)
        })
        .collect()
}

#[test]
fn sparse_sources_keep_live_closures_and_use_listing_rank() {
    let active = [
        json!({"id":"L-a","points":0,"readiness":"ready","generated":true,
               "proved":true,"resolved":true,"refutation":true,"answer_review":true,
               "claims_closed":true,"grace_period":true,"file":"lean/Example/A.lean"}),
        json!({"id":"L-b","file":"lean/Other.lean","statement":"Other"}),
        json!({"id":"L-cut-c","generated":false}),
        json!({"id":"L-d"}),
    ];
    let manifest = json!({"catalogue_revision":REV,"gaps":[
        {"id":"L-a","statement":"Synthetic","points":99,"readiness":"blocked","generated":false,
         "proved":false,"resolved":false,"refutation":false,"answer_review":false,
         "claims_closed":false,"grace_period":false},
        {"id":"L-d","generated":true},
        {"id":"L-unlisted"}
    ]});
    let registry = json!({"gaps":[
        {"id":"L-a"},
        {"id":"L-b","generated":true,"statement":"Registered","module":"Example.B"},
        {"id":"L-unknown"}
    ]});
    let result = merge(
        &[desk(&manifest, &registry, &active)],
        &host(&[]),
        &Value::Null,
        12.5,
    )
    .unwrap();
    assert_eq!(result.items.len(), 4);
    let a = &result.items["L-a"];
    assert_eq!(a.problem, "goldbach");
    assert_eq!(a.revision, REV);
    assert!(a.listed);
    assert_eq!(a.points, Some(0));
    assert_eq!(a.readiness.as_deref(), Some("ready"));
    assert_eq!(a.metadata["points"], 99);
    assert_eq!(a.registered.as_ref().unwrap()["module"], "Example.A");
    for flag in [
        "proved",
        "resolved",
        "refutation",
        "answer_review",
        "claims_closed",
        "grace_period",
    ] {
        assert_eq!(a.metadata[flag], true, "{flag}");
    }
    assert_eq!(
        result.items["L-b"].registered.as_ref().unwrap(),
        &registry["gaps"][1]
    );
    assert_eq!(result.items["L-cut-c"].registered, None);
    for item in result.items.values() {
        assert_eq!(item.metadata["generated"], true);
        assert_eq!(item.first_seen_at, Some(12.5));
    }
}

#[test]
fn discovery_precedes_import_and_replays_without_resetting_zero_or_fractional_times() {
    let previous = json!({
        "catalogue":{"L-zero":{"problem":"goldbach","first_seen_at":0,"inactive":true},
                     "L-return":{"problem":"goldbach","first_seen_at":null,"points":12,"readiness":"old"}},
        "first_seen":{"L-zero":8,"L-return":2.25,"L-other":1},
        "public_details":{"L-other":{"revision":"untouched"}}
    });
    let manifest = json!({"catalogue_revision":REV,"gaps":[]});
    let registry = json!({"gaps":[]});
    let rows = [
        json!({"id":"L-zero"}),
        json!({"id":"L-new"}),
        json!({"id":"L-return"}),
    ];
    let desks = [desk(&manifest, &registry, &rows)];
    let existing = host(&["L-zero", "L-return"]);
    let result = merge(&desks, &existing, &previous, 10.5).unwrap();
    assert_eq!(result.items["L-zero"].first_seen_at, Some(0.));
    assert_eq!(result.items["L-return"].first_seen_at, Some(2.25));
    assert_eq!(result.items["L-return"].points, None);
    assert_eq!(result.items["L-return"].readiness, None);
    assert_eq!(result.items["L-new"].first_seen_at, Some(10.5));
    assert_eq!(
        json!(result.first_seen),
        json!({"L-zero":0,"L-return":2.25,"L-new":10.5,"L-other":1})
    );
    assert!(!result.retained.contains_key("L-new"));
    let mut replay = previous.clone();
    replay["first_seen"] = json!(result.first_seen);
    assert_eq!(merge(&desks, &existing, &replay, 200.).unwrap(), result);
}

#[test]
fn desk_order_preserves_distinct_revisions_and_explicit_modules() {
    let main = json!({"catalogue_revision":REV,"gaps":[]});
    let other = json!({"catalogue_revision":"a".repeat(40),"gaps":[
        {"id":"L-y","statement":"Synthetic","file":"lean/Example/Y.lean","module":"Explicit"}
    ]});
    let registry = json!({"gaps":[]});
    let x = [json!({"id":"L-x"})];
    let y = [json!({"id":"L-y"})];
    let mut desks = [
        desk(&main, &registry, &x),
        DeskSnapshot {
            problem: "desk-2",
            available: None,
            ..desk(&other, &registry, &y)
        },
    ];
    let previous = json!({"catalogue":null,"first_seen":{"L-y":1.5}});
    let result = merge(&desks, &host(&[]), &previous, 7.).unwrap();
    desks.reverse();
    assert_eq!(merge(&desks, &host(&[]), &previous, 7.).unwrap(), result);
    assert_eq!(result.items["L-x"].revision, REV);
    assert_eq!(result.items["L-x"].metadata["generated"], false);
    let item = &result.items["L-y"];
    assert_eq!(item.problem, "desk-2");
    assert_eq!(item.revision, "a".repeat(40));
    assert_eq!(item.registered.as_ref().unwrap()["module"], "Explicit");
    assert_eq!(json!(result.first_seen), json!({"L-x":7.0,"L-y":1.5}));
}

#[test]
fn unlisted_host_tasks_retain_metadata_and_missing_conflicts_stay_quarantined() {
    let previous = json!({
        "catalogue":{
            "L-removed":{"problem":"goldbach","gap":{"id":"L-removed","statement":"Synthetic","depth":2},
                         "inactive":true,"root":"r","claims_only_pause":true,"first_seen_at":4.5,
                         "points":20,"readiness":"ready","generated":false,"extra":"retained"},
            "L-legacy":{"problem":"goldbach","gap":{"id":"L-legacy"}},
            "L-failed":{"problem":"goldbach","refresh_failed":true},
            "L-known":{"problem":"goldbach","points":45,"readiness":"blocked"},
            "L-outside":{"problem":"another","inactive":true,"root":"other"},
            "L-not-on-host":{"problem":"goldbach","gap":{"id":"L-not-on-host"}}
        },
        "first_seen":{"L-known":3,"L-not-on-host":1}
    });
    let existing = host(&[
        "L-removed",
        "L-legacy",
        "L-failed",
        "L-known",
        "L-published",
        "L-outside",
        "L-local",
    ]);
    let manifest = json!({"catalogue_revision":REV,"gaps":[{"id":"L-published","points":10}]});
    let registry = json!({"gaps":[{"id":"L-known","statement":"Registered"}]});
    let result = merge(
        &[desk(&manifest, &registry, &[])],
        &existing,
        &previous,
        80.,
    )
    .unwrap();
    assert_eq!(result.items.len(), 4);
    assert!(result.items.values().all(|item| !item.listed));
    let removed = &result.items["L-removed"];
    assert_eq!(
        removed.registered.as_ref().unwrap(),
        &previous["catalogue"]["L-removed"]["gap"]
    );
    assert_eq!(
        removed.metadata,
        json!({"id":"L-removed","generated":false,"claims_closed":false})
    );
    assert_eq!(removed.first_seen_at, Some(4.5));
    assert_eq!(removed.points, Some(20));
    assert_eq!(removed.readiness.as_deref(), Some("ready"));
    assert_eq!(result.items["L-legacy"].metadata["generated"], true);
    assert_eq!(result.items["L-known"].points, Some(45));
    assert_eq!(
        result.items["L-known"].readiness.as_deref(),
        Some("blocked")
    );
    assert_eq!(result.items["L-known"].first_seen_at, Some(3.));
    assert_eq!(result.items["L-published"].first_seen_at, None);
    assert_eq!(result.items["L-published"].points, None);
    assert_eq!(json!(result.first_seen), previous["first_seen"]);
    let mut expected = previous["catalogue"].clone();
    expected.as_object_mut().unwrap().remove("L-not-on-host");
    assert_eq!(json!(result.retained), expected);
}

#[test]
fn duplicate_rows_or_desks_never_partially_advance_discovery() {
    let previous = json!({"catalogue":null,"first_seen":{"L-old":3}});
    let original = previous.clone();
    let manifest = json!({"catalogue_revision":REV,"gaps":[]});
    let registry = json!({"gaps":[]});
    let active = [json!({"id":"L-new"})];
    let duplicate = [json!({"id":"L-other"}), json!({"id":"L-other","points":3})];
    let repeated = json!({"catalogue_revision":REV,"gaps":duplicate});
    for (problem, second) in [
        ("other", desk(&manifest, &registry, &duplicate)),
        ("other", desk(&repeated, &registry, &[])),
        ("other", desk(&manifest, &repeated, &[])),
        ("other", desk(&manifest, &registry, &active)),
        ("goldbach", desk(&manifest, &registry, &[])),
    ] {
        let desks = [
            desk(&manifest, &registry, &active),
            DeskSnapshot { problem, ..second },
        ];
        assert_eq!(
            merge(&desks, &host(&[]), &previous, 10.),
            Err(MergeError::Duplicate)
        );
        assert_eq!(previous, original);
    }
}

#[test]
fn a_missing_conflict_still_reserves_its_id_in_either_desk_order() {
    let previous = json!({"catalogue":{"L-conflict":{"problem":"goldbach","refresh_failed":true}}});
    let existing = host(&["L-conflict"]);
    let manifest = json!({"catalogue_revision":REV,"gaps":[]});
    let registry = json!({"gaps":[]});
    let rows = [json!({"id":"L-conflict"})];
    let mut desks = [
        desk(&manifest, &registry, &[]),
        DeskSnapshot {
            problem: "other",
            ..desk(&manifest, &registry, &rows)
        },
    ];
    for _ in 0..2 {
        assert_eq!(
            merge(&desks, &existing, &previous, 20.),
            Err(MergeError::Duplicate)
        );
        desks.reverse();
    }
}

#[test]
fn incomplete_or_malformed_snapshots_cannot_imply_removal() {
    let previous = json!({"catalogue":{"L-old":{"problem":"goldbach","gap":{"id":"L-old"}}}});
    let manifest = json!({"catalogue_revision":REV,"gaps":[]});
    let registry = json!({"gaps":[]});
    let missing = json!({"catalogue_revision":REV});
    let bad_revision = json!({"catalogue_revision":"abc","gaps":[]});
    let invalid_id = [json!({"id":"L--bad"})];
    let too_long = [json!({"id":format!("L-{}", "x".repeat(199))})];
    let invalid_flag = [json!({"id":"L-a","proved":"false"})];
    for snapshot in [
        DeskSnapshot {
            available: Some(1),
            ..desk(&manifest, &registry, &[])
        },
        desk(&missing, &registry, &[]),
        desk(&manifest, &missing, &[]),
        desk(&bad_revision, &registry, &[]),
        desk(&manifest, &registry, &invalid_id),
        desk(&manifest, &registry, &too_long),
        desk(&manifest, &registry, &invalid_flag),
        DeskSnapshot {
            problem: "bad/desk",
            ..desk(&manifest, &registry, &[])
        },
    ] {
        assert_eq!(
            merge(&[snapshot], &host(&["L-old"]), &previous, 10.),
            Err(MergeError::InvalidSnapshot)
        );
    }
}

#[test]
fn invalid_clocks_or_history_never_create_a_new_first_seen_time() {
    let manifest = json!({"catalogue_revision":REV,"gaps":[]});
    let registry = json!({"gaps":[]});
    let active = [json!({"id":"L-a"})];
    let desks = [desk(&manifest, &registry, &active)];
    let existing = host(&["L-removed"]);
    for now in [-1., f64::NAN, f64::INFINITY] {
        assert_eq!(
            merge(&desks, &existing, &Value::Null, now),
            Err(MergeError::InvalidTime)
        );
    }
    for previous in [
        json!({"catalogue":[]}),
        json!({"first_seen":{"L-a":-1}}),
        json!({"catalogue":{"L-a":{"first_seen_at":"yesterday"}}}),
        json!({"catalogue":{"L-removed":{"problem":"goldbach","gap":{"id":"L-different"}}}}),
    ] {
        assert_eq!(
            merge(&desks, &existing, &previous, 10.),
            Err(MergeError::InvalidHistory)
        );
    }
}
