use super::*;

#[test]
fn local_background_lock_is_explicit_and_never_silently_disabled() {
    let parse = |path: Option<&str>, enabled: &str| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_BACKGROUND_TASKS" => Some(enabled.into()),
            "PROOFMESH_RUST_BACKGROUND_LOCK_FILE" => path.map(str::to_owned),
            _ => None,
        })
    };
    assert!(parse(None, "1").unwrap().background_lock_file.is_none());
    for path in ["", "  ", "relative.lock"] {
        assert!(parse(Some(path), "1")
            .unwrap_err()
            .contains("BACKGROUND_LOCK_FILE"));
    }
    let path = "/etc/proofmesh/host-background.lock";
    assert!(parse(Some(path), "0")
        .unwrap_err()
        .contains("BACKGROUND_LOCK_FILE"));
    let configured = parse(Some(path), "1");
    if cfg!(target_os = "linux") {
        let config = configured.unwrap();
        assert_eq!(config.background_lock_file, Some(PathBuf::from(path)));
        assert!(!format!("{config:?}").contains(path));
    } else {
        assert!(configured.is_err());
    }
}

#[test]
fn host_never_reads_retired_env_vars() {
    let retired = [
        "PROOFMESH_RUST_PATROL_INTERVAL_SECS",
        "PROOFMESH_IMPORT_SIGNATURE_INDEX",
        "PROOFMESH_TOOLKIT_CATALOG",
        "PROOFMESH_VERIFIER_BASELINE_POLICY",
        "PROOFMESH_RUST_QUEUE_POLL_MS",
        "PROOFMESH_RUST_WORKER_STALE_SECS",
        "PROOFMESH_RUST_JOB_LEASE_TTL_SECS",
        "PROOFMESH_RUST_NATIVE_VERIFICATION",
        "PM_DRAFT_URL",
        "PM_DRAFT_SUBMIT_TOKEN",
        "PM_VERIFIER_POOL_URL",
        "PM_VERIFIER_POOL_TOKEN",
        "PROOFMESH_EVENT_CONSUMER",
        "PROOFMESH_FALLBACK_UPSTREAM",
    ];
    let database = |key: &str| {
        (key == "PROOFMESH_DATABASE_URL").then(|| "postgres://localhost/unused".to_owned())
    };
    let cfg = HostConfig::from_lookup(|key| {
        assert!(!retired.contains(&key), "unexpected lookup of {key}");
        match key {
            "PROOFMESH_CAPABILITIES" => Some("core-read,patrol,verifiers".to_owned()),
            _ => database(key),
        }
    })
    .unwrap();
    assert_eq!(cfg, HostConfig::from_lookup(database).unwrap());
}

#[test]
fn host_no_longer_reads_adapter_settings() {
    HostConfig::from_lookup(|key| {
        assert!(!key.contains("GOLDBACH") && key != "PROOFMESH_REPORT_SECRET");
        (key == "PROOFMESH_DATABASE_URL").then(|| "postgres://localhost/unused".into())
    })
    .unwrap();
}

#[test]
fn optional_origin_omits_blank_values_and_trims_nonblank_input() {
    let load = |val: &str| {
        HostConfig::from_lookup(|name| match name {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_ROUTES" => Some("health".into()),
            "PROOFMESH_ORIGIN" => Some(val.into()),
            _ => None,
        })
        .unwrap()
    };
    let missing = load("  \t ");
    assert_eq!(missing.github_origin, None);
    let supplied = load("  example  ");
    assert_eq!(supplied.github_origin.as_deref(), Some("example"));
}

#[test]
fn postgres_read_pool_configuration_parses_shared_and_isolated_modes() {
    let load = |read_max: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_PG_READ_MAX_CONNECTIONS" => read_max.map(str::to_owned),
            _ => None,
        })
    };

    assert_eq!(load(None).unwrap().pg_read_max_connections, None);
    assert_eq!(load(Some("")).unwrap().pg_read_max_connections, None);
    assert_eq!(load(Some("0")).unwrap().pg_read_max_connections, None);
    assert_eq!(load(Some("8")).unwrap().pg_read_max_connections, Some(8));
    assert_eq!(load(Some("64")).unwrap().pg_read_max_connections, Some(64));

    for value in ["-1", "65", "abc"] {
        assert!(
            load(Some(value)).is_err(),
            "invalid read pool size {value:?} must fail startup"
        );
    }
}

#[test]
fn private_live_cache_env_var_defaults_parses_and_validates() {
    let parse = |public: Option<&str>, private: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_PUBLIC_LIVE_CACHE_SECS" => public.map(str::to_owned),
            "PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS" => private.map(str::to_owned),
            _ => None,
        })
    };

    // Unset inherits min(public_live_cache, 2s) for backward compatibility.
    assert_eq!(
        parse(None, None).unwrap().private_live_cache,
        Duration::from_secs(2)
    );
    assert_eq!(
        parse(Some("0"), None).unwrap().private_live_cache,
        Duration::ZERO
    );
    assert_eq!(
        parse(Some("1"), None).unwrap().private_live_cache,
        Duration::from_secs(1)
    );
    assert_eq!(
        parse(Some("10"), None).unwrap().private_live_cache,
        Duration::from_secs(2)
    );
    assert_eq!(
        parse(Some("10"), Some("   ")).unwrap().private_live_cache,
        Duration::from_secs(2)
    );

    // Explicit value overrides the 2s cap independently of public_live_cache.
    assert_eq!(
        parse(Some("2"), Some("7.5")).unwrap().private_live_cache,
        Duration::from_millis(7500)
    );
    assert_eq!(
        parse(Some("10"), Some("0")).unwrap().private_live_cache,
        Duration::ZERO
    );
    assert_eq!(
        parse(Some("2"), Some("3600")).unwrap().private_live_cache,
        Duration::from_secs(3600)
    );

    for invalid in ["-0.1", "3600.1", "NaN", "inf", "abc"] {
        let err = parse(None, Some(invalid)).unwrap_err();
        assert!(
            err.contains("PROOFMESH_RUST_PRIVATE_LIVE_CACHE_SECS"),
            "unexpected error for {invalid:?}: {err}"
        );
    }
}
