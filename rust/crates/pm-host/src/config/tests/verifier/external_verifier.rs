#[test]
fn router_terminal_requires_dedicated_credentials_and_redacts_debug_output() {
    let submit = "submit-secret-0123456789abcdef012345";
    let callback = "quarantine-secret-0123456789abcdef012345";
    let config = |token: &str| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
            "PM_VERIFY_SUBMIT_TOKEN" => Some(submit.into()),
            "PM_VERIFY_RECEIPT_KEY" => Some("receipt-secret-0123456789abcdef01234".into()),
            "PM_VERIFY_WORKER_ID" => Some("worker-1".into()),
            "PM_VERIFY_QUARANTINE_TOKEN" => Some(callback.into()),
            "PM_VERIFY_ROUTER_TERMINAL_TOKEN" => Some(token.into()),
            _ => None,
        })
    };
    assert!(config("").unwrap().verifier_router_terminal_token.is_none());
    for bad in [submit, callback, "short"] {
        assert!(config(bad).is_err());
    }
    let token = "terminal-secret-0123456789abcdef012345";
    let enabled = config(token).unwrap();
    assert_eq!(
        enabled.verifier_router_terminal_token.as_deref(),
        Some(token)
    );
    assert!(!format!("{enabled:?}").contains(token));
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
