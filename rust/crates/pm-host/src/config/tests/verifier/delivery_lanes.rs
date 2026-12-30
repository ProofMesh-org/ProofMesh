#[test]
fn verifier_delivery_lanes_are_explicit_project_scoped_and_isolated() {
    let parse = |values: &BTreeMap<&str, &str>| {
        HostConfig::from_lookup(|k| values.get(k).map(|s| (*s).to_owned()))
    };
    let mut values = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PROOFMESH_CAPABILITIES", "projects"),
        ("PM_VERIFY_BUILD_L1_PROJECT_ID", "alpha"),
        ("PM_VERIFY_BUILD_L1_URL", "http://127.0.0.1:8901"),
        ("PM_VERIFY_BUILD_L1_WORKER_ID", "builder"),
        (
            "PM_VERIFY_BUILD_L1_SUBMIT_TOKEN",
            "submit-builder-012345678901234567890",
        ),
        (
            "PM_VERIFY_BUILD_L1_RECEIPT_KEY",
            "receipt-builder-012345678901234567890",
        ),
        ("PM_VERIFY_BUILD_L1_ENVIRONMENT", "tools:build-l1"),
    ]);
    let off = parse(&values).unwrap();
    assert!(!off.background_tasks && off.delivery_verifiers.is_empty());
    values.insert("PM_VERIFY_DELIVERY_LANES", "BUILD_L1");
    let on = parse(&values).unwrap();
    assert!(on.background_tasks && on.external_verifier.is_none());
    assert_eq!(on.delivery_verifiers.len(), 1);
    let (project, route) = &on.delivery_verifiers[0];
    assert_eq!(project, "alpha");
    assert_eq!(
        route.trusted.as_ref().unwrap().capability,
        "lean4:module-build"
    );
    assert!(!format!("{on:?}").contains("builder-0123"));
    for (k, v) in [
        ("PM_VERIFY_DELIVERY_LANES", "BUILD_L1,BUILD_L1"),
        ("PM_VERIFY_DELIVERY_LANES", "UNKNOWN"),
        ("PM_VERIFY_BUILD_L1_PROJECT_ID", "*"),
        ("PM_VERIFY_BUILD_L1_ENVIRONMENT", "tools:build-l2"),
        ("PM_VERIFY_BUILD_L1_ENVIRONMENT", "tools"),
        ("PM_VERIFY_BUILD_L1_URL", "http://external.invalid"),
        (
            "PM_VERIFY_BUILD_L1_RECEIPT_KEY",
            values["PM_VERIFY_BUILD_L1_SUBMIT_TOKEN"],
        ),
        ("PM_VERIFY_BUILD_L1_PLANS", "/nonexistent"),
    ] {
        let mut bad = values.clone();
        bad.insert(k, v);
        assert!(parse(&bad).is_err(), "unexpectedly accepted {k}");
    }
    values.extend([
        ("PM_VERIFY_DELIVERY_LANES", "BUILD_L1,AXIOMS"),
        ("PM_VERIFY_AXIOMS_PROJECT_ID", "alpha"),
        ("PM_VERIFY_AXIOMS_ENVIRONMENT", "audit436"),
        ("PM_VERIFY_AXIOMS_URL", "http://127.0.0.1:8902"),
        ("PM_VERIFY_AXIOMS_WORKER_ID", "audit"),
        (
            "PM_VERIFY_AXIOMS_SUBMIT_TOKEN",
            "submit-audit-012345678901234567890",
        ),
        (
            "PM_VERIFY_AXIOMS_RECEIPT_KEY",
            "receipt-audit-012345678901234567890",
        ),
    ]);
    assert_eq!(parse(&values).unwrap().delivery_verifiers.len(), 2);
    for key in ["URL", "WORKER_ID", "SUBMIT_TOKEN", "RECEIPT_KEY"] {
        let mut bad = values.clone();
        let duplicate = values[format!("PM_VERIFY_BUILD_L1_{key}").as_str()];
        *bad.get_mut(format!("PM_VERIFY_AXIOMS_{key}").as_str())
            .unwrap() = duplicate;
        assert!(parse(&bad).is_err(), "duplicate {key}");
    }
    values.extend([
        ("PM_VERIFY_DELIVERY_LANES", "L1"),
        ("PM_VERIFY_L1_PROJECT_ID", "alpha"),
        ("PM_VERIFY_L1_ENVIRONMENT", "lean436"),
        ("PM_VERIFY_L1_URL", "http://127.0.0.1:8903"),
        ("PM_VERIFY_L1_WORKER_ID", "scoped"),
        (
            "PM_VERIFY_L1_SUBMIT_TOKEN",
            "submit-scoped-012345678901234567890",
        ),
        (
            "PM_VERIFY_L1_RECEIPT_KEY",
            "receipt-scoped-012345678901234567890",
        ),
    ]);
    assert!(parse(&values).unwrap().external_verifier.is_none());
    values.extend([
        ("PM_VERIFY_URL", "http://127.0.0.1:8904"),
        ("PM_VERIFY_WORKER_ID", "global"),
        (
            "PM_VERIFY_SUBMIT_TOKEN",
            "submit-global-012345678901234567890",
        ),
        (
            "PM_VERIFY_RECEIPT_KEY",
            "receipt-global-012345678901234567890",
        ),
    ]);
    assert!(parse(&values).is_err(), "overlapping L1 routes");
}
