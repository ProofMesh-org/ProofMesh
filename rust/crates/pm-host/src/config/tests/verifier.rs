use super::*;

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

#[test]
fn external_verifier_config_defaults_off_and_fails_closed_on_partial_or_invalid_inputs() {
    // Default unset leaves external verifier disabled (migration 0026 behavior preserved).
    let minimal = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .unwrap();
    assert!(minimal.external_verifier.is_none());

    // Partial trusted config must fail closed.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        _ => None,
    })
    .is_err());

    // Non-loopback plain HTTP verifier URL must be rejected.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://verifier.internal:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
        _ => None,
    })
    .is_err());

    // Reusing submit token as receipt key must fail closed.
    let reused = "shared-secret-0123456789abcdef012345";
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some(reused.into()),
        "PM_VERIFY_RECEIPT_KEY" => Some(reused.into()),
        "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
        _ => None,
    })
    .is_err());

    // Quarantine callback token must be >= 32 ASCII chars, must not start with
    // `pmt_`, and must be distinct from PM_VERIFY_* secrets.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some("too-short".into()),
        _ => None,
    })
    .is_err());
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some("pmt_0123456789abcdef0123456789abcdef".into()),
        _ => None,
    })
    .is_err());
    // Wildcard worker_id (`*`) is forbidden for non-L1 capabilities.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_CAPABILITY" => Some("lab725:holdout-check".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        _ => None,
    })
    .is_err());

    // Orphan reconcile interval, invalid toolchain, empty fallback CSV, and
    // cross-group secret reuse must fail closed.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_RECONCILE_INTERVAL_MS" => Some("2000".into()),
        _ => None,
    })
    .is_err());
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_RECEIPT_FALLBACK_KEYS" => Some("old-receipt-secret-0123456789abcdef,".into()),
        "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
        _ => None,
    })
    .is_err());
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some("receipt-secret-0123456789abcdef01234".into()),
        _ => None,
    })
    .is_err());

    // Partial same-host plan config or invalid toolchain must fail closed.
    let abs_root = std::env::temp_dir();
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
        "PM_VERIFY_PLANS" => Some(abs_root.join("plans").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_BIN" => Some(abs_root.join("lean").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_DIR" => Some(abs_root.join("lean-proj").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_TOOLCHAIN" => Some("bad-toolchain".into()),
        "PM_VERIFY_LAKE_MANIFEST_SHA256" => Some("a".repeat(64)),
        "PM_VERIFY_PROJECT_REVISION" => Some("b".repeat(40)),
        _ => None,
    })
    .is_err());

    // Wildcard worker_id (`*`) requires a quarantine token (fail-closed),
    // accepts deprecated PM_VERIFY_HOST_CALLBACK_TOKEN alias, and fails closed
    // when both env vars are set with differing values.
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        _ => None,
    })
    .is_err());
    let alias_cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_HOST_CALLBACK_TOKEN" => Some("quarantine-secret-0123456789abcdef01".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        alias_cfg.verifier_quarantine_token.as_deref(),
        Some("quarantine-secret-0123456789abcdef01")
    );
    assert!(HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some("quarantine-secret-0123456789abcdef01".into()),
        "PM_VERIFY_HOST_CALLBACK_TOKEN" => Some("different-secret-0123456789abcdef012".into()),
        _ => None,
    })
    .is_err());

    // Valid full unified L1 pool (wildcard worker_id + same-host plans + quarantine token) parses cleanly.
    let full = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("https://verifier.example.org".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("submit-secret-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
        "PM_VERIFY_RECEIPT_FALLBACK_KEYS" => Some("old-receipt-secret-0123456789abcdef".into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some("quarantine-secret-0123456789abcdef01".into()),
        "PM_VERIFY_PLANS" => Some(abs_root.join("plans").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_BIN" => Some(abs_root.join("lean").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_DIR" => Some(abs_root.join("lean-proj").to_string_lossy().into_owned()),
        "PM_VERIFY_LEAN_TOOLCHAIN" => Some("leanprover/lean4:v4.36.0".into()),
        "PM_VERIFY_LAKE_MANIFEST_SHA256" => Some("a".repeat(64)),
        "PM_VERIFY_PROJECT_REVISION" => Some("b".repeat(40)),
        "PM_VERIFY_RECONCILE_INTERVAL_MS" => Some("1500".into()),
        _ => None,
    })
    .unwrap();
    let ext = full.external_verifier.as_ref().unwrap();
    let trusted = ext.trusted.as_ref().unwrap();
    assert_eq!(trusted.url, "https://verifier.example.org");
    assert_eq!(trusted.worker_id, "*");
    assert_eq!(trusted.capability, "lean4:l1");
    assert_eq!(trusted.environment_id, "lean436");
    assert_eq!(trusted.fallback_receipt_keys.len(), 1);
    assert!(trusted.same_host_plans.is_some());
    assert_eq!(
        full.verifier_quarantine_token.as_deref(),
        Some("quarantine-secret-0123456789abcdef01")
    );
    assert_eq!(
        ext.reconcile_interval,
        std::time::Duration::from_millis(1500)
    );
}

#[test]
fn required_modules_configuration_is_validated_and_scoped() {
    let base = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PM_VERIFY_URL", "http://127.0.0.1:8791"),
        (
            "PM_VERIFY_SUBMIT_TOKEN",
            "submit-secret-0123456789abcdef012345",
        ),
        (
            "PM_VERIFY_RECEIPT_KEY",
            "receipt-secret-0123456789abcdef01234",
        ),
        ("PM_VERIFY_WORKER_ID", "worker-1"),
    ]);
    let parse = |values: &BTreeMap<&str, &str>| {
        HostConfig::from_lookup(|key| values.get(key).map(|v| (*v).to_owned()))
    };
    assert!(parse(&base)
        .unwrap()
        .external_verifier
        .unwrap()
        .trusted
        .unwrap()
        .required_modules
        .is_empty());
    let mut values = base.clone();
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.B, Lib.A");
    assert_eq!(
        parse(&values)
            .unwrap()
            .external_verifier
            .unwrap()
            .trusted
            .unwrap()
            .required_modules,
        BTreeSet::from(["Lib.A".to_owned(), "Lib.B".to_owned()])
    );
    for raw in [
        "Lib.A,",
        "Lib.A,,Lib.B",
        "Lib.A,Lib.A",
        "Lib.A\nimport Evil",
        "Lib..A",
        "../Bad",
    ] {
        values.insert("PM_VERIFY_REQUIRED_MODULES", raw);
        assert!(parse(&values).is_err(), "{raw}");
    }
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.A");
    let too_many = (0..129)
        .map(|n| format!("Lib.M{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let too_long = " ".repeat(8193);
    for raw in [too_many.as_str(), too_long.as_str()] {
        values.insert("PM_VERIFY_REQUIRED_MODULES", raw);
        assert!(parse(&values).is_err());
    }
    values.insert("PM_VERIFY_REQUIRED_MODULES", "Lib.A");
    let root = std::env::temp_dir();
    let with_plans = |required: bool| {
        HostConfig::from_lookup(|key| match key {
            "PM_VERIFY_PLANS" => Some(root.join("plans").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_BIN" => Some(root.join("lean").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_DIR" => Some(root.join("project").to_string_lossy().into_owned()),
            "PM_VERIFY_LEAN_TOOLCHAIN" => Some("leanprover/lean4:v4.36.0".into()),
            "PM_VERIFY_LAKE_MANIFEST_SHA256" => Some("a".repeat(64)),
            "PM_VERIFY_PROJECT_REVISION" => Some("b".repeat(40)),
            "PM_VERIFY_REQUIRED_MODULES" if required => Some("Lib.A".into()),
            _ => base.get(key).map(|v| (*v).to_owned()),
        })
    };
    assert!(with_plans(false).is_ok());
    assert!(with_plans(true).is_err());
    values.insert("PM_VERIFY_CAPABILITY", "lean4:l1-glue");
    assert!(parse(&values).is_err());
    assert!(parse(&BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PM_VERIFY_REQUIRED_MODULES", "Lib.A"),
    ]))
    .is_err());
}

#[test]
fn multi_merge_env_vars_parse_validate_and_reject_weak_or_reused_secrets() {
    let valid_token = "mm-bearer-token-0123456789abcdef0123";
    let valid_key = "mm-receipt-key-fedcba98765432109876";
    let valid_fallback = "mm-fallback-key-11223344556677889900";

    // Unset leaves multi_merge disabled (None).
    let none = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .unwrap();
    assert!(none.multi_merge.is_none());

    // Valid pair + fallback parses cleanly.
    let ok = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS" => Some(format!(" {valid_fallback} , ")),
        _ => None,
    })
    .unwrap();
    let mm = ok.multi_merge.expect("multi_merge config");
    assert_eq!(mm.auth_token, valid_token);
    assert_eq!(mm.receipt_key, valid_key);
    assert_eq!(mm.fallback_receipt_keys, vec![valid_fallback.to_owned()]);

    // Partial configuration must fail closed.
    let partial = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        _ => None,
    });
    assert!(partial.is_err());

    // Short (< 32 chars) secrets must be rejected.
    let weak = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some("too-short-token".into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        _ => None,
    });
    assert!(weak.is_err());

    // Reusing token as receipt key must be rejected.
    let same = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_token.into()),
        _ => None,
    });
    assert!(same.is_err());

    // Reusing PM_VERIFY_RECEIPT_KEY as PM_MULTI_MERGE_RECEIPT_KEY must be rejected.
    let cross_reused = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some("verify-submit-0123456789abcdef012345".into()),
        "PM_VERIFY_RECEIPT_KEY" => Some(valid_key.into()),
        "PM_VERIFY_WORKER_ID" => Some("trusted-worker-1".into()),
        "PM_MULTI_MERGE_TOKEN" => Some(valid_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(valid_key.into()),
        _ => None,
    });
    assert!(cross_reused.is_err());
}
