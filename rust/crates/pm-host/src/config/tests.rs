use pm_router::TrafficMode;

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
fn retired_routes_do_not_change_the_configured_takeover_set() {
    for source in [
        "PROOFMESH_CAPABILITIES",
        "PROOFMESH_RUST_ROUTES",
        "PROOFMESH_RUST_TAKEOVER",
    ] {
        let config = |routes: &str| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
                name if name == source => Some(routes.into()),
                _ => None,
            })
        };
        for old in [
            "research-closeout",
            "closeout",
            "verifiers",
            "invites",
            "github-device",
            "auth-device",
            "device",
            "goldbach-ops",
            "sync-health",
            "goldbach-sync",
            "reflux-congestion",
            "goldbach-reflux",
            "task-breaker",
            "goldbach-breaker",
        ] {
            let routes = format!("health, {old}, runtime,live, {old},");
            assert_eq!(
                config(&routes).unwrap().routes,
                config("health,runtime,live").unwrap().routes
            );
            assert!(config(old).unwrap().routes.is_empty());
        }
        assert!(config("health,closeout,typo").is_err());
        assert!(config("research-closeout-extra").is_err());
        assert!(config("health,,closeout").is_err());
    }
}

#[test]
fn member_tokens_accept_three_tier_role_aliases() {
    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
        "PROOFMESH_RUST_MEMBER_TOKENS" => {
            Some("Ada:k-ada:member;Grace:k-grace:maintainer;Ops:k-ops:admin".to_owned())
        }
        _ => None,
    })
    .unwrap();
    assert_eq!(cfg.member_tokens.len(), 3);
    assert_eq!(cfg.member_tokens[0].roles, vec!["member"]);
    assert_eq!(cfg.member_tokens[1].roles, vec!["maintainer"]);
    assert_eq!(cfg.member_tokens[2].roles, vec!["admin"]);
}

#[test]
fn traffic_defaults_to_observe_and_rejects_invalid_settings() {
    assert_eq!(traffic_config(&|_| None).unwrap(), TrafficConfig::default());
    for (key, value) in [
        ("PROOFMESH_TRAFFIC_MODE", "enabled"),
        ("PROOFMESH_TRAFFIC_GLOBAL_BPS", "0"),
        ("PROOFMESH_TRAFFIC_DAILY_BYTES", "-1"),
        ("PROOFMESH_TRAFFIC_BURST_SECONDS", "0"),
    ] {
        assert!(traffic_config(&|name| (key == name).then(|| value.into())).is_err());
    }
    let config = traffic_config(&|key| match key {
        "PROOFMESH_TRAFFIC_MODE" => Some("enforce".into()),
        "PROOFMESH_TRAFFIC_MEMBER_BPS" => Some("512".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(config.mode, TrafficMode::Enforce);
    assert_eq!(config.member_bytes_per_sec, 512);
}

#[test]
fn retired_env_vars_are_ignored_for_rolling_upgrade() {
    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
        "PROOFMESH_CAPABILITIES" => Some("core-read,patrol,verifiers".to_owned()),
        "PROOFMESH_RUST_PATROL_INTERVAL_SECS" => Some("60".to_owned()),
        "PROOFMESH_IMPORT_SIGNATURE_INDEX" => Some("/nonexistent/signatures.json".to_owned()),
        "PROOFMESH_TOOLKIT_CATALOG" => Some("/nonexistent/toolkit.json".to_owned()),
        "PROOFMESH_VERIFIER_BASELINE_POLICY" => Some("/nonexistent/baseline.json".to_owned()),
        "PROOFMESH_RUST_QUEUE_POLL_MS" => Some("1000".to_owned()),
        "PROOFMESH_RUST_WORKER_STALE_SECS" => Some("90".to_owned()),
        "PROOFMESH_RUST_JOB_LEASE_TTL_SECS" => Some("60".to_owned()),
        "PROOFMESH_RUST_NATIVE_VERIFICATION" => Some("1".to_owned()),
        "PROOFMESH_EVENT_CONSUMER" => Some("1".to_owned()),
        _ => None,
    })
    .expect(
        "retired patrol, catalog, and built-in verifier env vars must be ignored with a warning",
    );
    assert_eq!(
        cfg.routes,
        RouteGroup::CORE_READ.into_iter().collect::<BTreeSet<_>>()
    );
    assert!(!cfg.background_tasks);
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
fn minimal_startup_defaults_to_core_read_without_exposing_write_routes() {
    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("minimal config with database url must succeed");

    let expected: BTreeSet<RouteGroup> = RouteGroup::CORE_READ.into_iter().collect();
    assert_eq!(cfg.routes, expected);
    assert!(!cfg.background_tasks);
    for restricted in [
        RouteGroup::Metrics,
        RouteGroup::Mcp,
        RouteGroup::Planner,
        RouteGroup::ProverAgents,
        RouteGroup::AdminControl,
        RouteGroup::Projects,
    ] {
        assert!(
            !cfg.routes.contains(&restricted),
            "minimal startup must not enable {restricted}"
        );
    }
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
fn capabilities_bundles_and_opt_in_composition() {
    let load = |caps: &str| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_CAPABILITIES" => Some(caps.into()),
            _ => None,
        })
    };

    let core = load("core").unwrap();
    assert_eq!(
        core.routes,
        RouteGroup::STANDARD_CORE
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    assert!(
        core.background_tasks,
        "core includes mcp -> background tasks on"
    );

    let core_read = load("core-read").unwrap();
    assert_eq!(
        core_read.routes,
        RouteGroup::CORE_READ.into_iter().collect::<BTreeSet<_>>()
    );
    assert!(!core_read.background_tasks);

    let with_projects = load("core, projects, ").unwrap();
    let mut expected_projects: BTreeSet<RouteGroup> =
        RouteGroup::STANDARD_CORE.into_iter().collect();
    expected_projects.insert(RouteGroup::Projects);
    assert_eq!(with_projects.routes, expected_projects);

    let with_retired_goldbach_ops = load("core-read,goldbach-ops").unwrap();
    assert_eq!(
        with_retired_goldbach_ops.routes,
        RouteGroup::CORE_READ.into_iter().collect::<BTreeSet<_>>()
    );

    let none = load("none").unwrap();
    assert!(none.routes.is_empty());

    for invalid in ["", "   ", "core,,projects", "core,not-a-capability", ","] {
        assert!(
            load(invalid).is_err(),
            "invalid PROOFMESH_CAPABILITIES {invalid:?} must be rejected"
        );
    }
}

#[test]
fn capabilities_take_precedence_over_legacy_route_variables() {
    // PROOFMESH_CAPABILITIES overrides both legacy variables.
    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_CAPABILITIES" => Some("core-read,projects".into()),
        "PROOFMESH_RUST_ROUTES" => Some("admin-control".into()),
        "PROOFMESH_RUST_TAKEOVER" => Some("agents".into()),
        _ => None,
    })
    .unwrap();
    assert!(cfg.routes.contains(&RouteGroup::Projects));
    assert!(!cfg.routes.contains(&RouteGroup::AdminControl));
    assert!(!cfg.routes.contains(&RouteGroup::ProverAgents));

    // Legacy PROOFMESH_RUST_ROUTES still works and beats PROOFMESH_RUST_TAKEOVER.
    let legacy_routes = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_RUST_ROUTES" => Some("health,runtime".into()),
        "PROOFMESH_RUST_TAKEOVER" => Some("tiers".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        legacy_routes.routes,
        [RouteGroup::Health, RouteGroup::Runtime]
            .into_iter()
            .collect()
    );

    // Legacy PROOFMESH_RUST_TAKEOVER alone still parses cleanly (empty allowed).
    let legacy_takeover = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_RUST_TAKEOVER" => Some("".into()),
        _ => None,
    })
    .unwrap();
    assert!(legacy_takeover.routes.is_empty());
}

#[test]
fn host_config_debug_redacts_all_sensitive_values() {
    let db_secret = "pg-super-secret-password-987654";
    let host_secret = "pm-host-secret-token-abcdef";
    let member_secret_a = "pm-member-secret-alpha-111111";
    let member_secret_b = "pm-member-secret-beta-222222";
    let github_secret = "gh-app-client-secret-zzzzzz";
    let verify_submit_secret = "pm-verify-submit-secret-0123456789abcdef";
    let verify_receipt_secret = "pm-verify-receipt-secret-fedcba9876543210";
    let verify_fallback_secret = "pm-verify-fallback-secret-1122334455667788";
    let quarantine_secret = "pm-quarantine-secret-99887766554433221100";
    let multi_merge_token = "pm-multi-merge-token-1234567890abcdef1234";
    let multi_merge_receipt_key = "pm-multi-merge-receipt-key-abcdef0123456789";
    let multi_merge_fallback_key = "pm-multi-merge-fallback-key-9876543210fedcba";

    let cfg = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some(format!(
            "postgres://pm_user:{db_secret}@db.internal:5432/proofmesh"
        )),
        "PROOFMESH_CAPABILITIES" => Some("core".into()),
        "PROOFMESH_RUST_HOST_TOKEN" => Some(host_secret.into()),
        "PROOFMESH_RUST_MEMBER_TOKENS" => Some(format!(
            "Ada:{member_secret_a}:prover;Ops:{member_secret_b}:admin"
        )),
        "PROOFMESH_GITHUB_CLIENT_ID" => Some("gh-client-public-id".into()),
        "PROOFMESH_GITHUB_CLIENT_SECRET" => Some(github_secret.into()),
        "PM_VERIFY_URL" => Some("http://127.0.0.1:8791".into()),
        "PM_VERIFY_SUBMIT_TOKEN" => Some(verify_submit_secret.into()),
        "PM_VERIFY_RECEIPT_KEY" => Some(verify_receipt_secret.into()),
        "PM_VERIFY_RECEIPT_FALLBACK_KEYS" => Some(verify_fallback_secret.into()),
        "PM_VERIFY_WORKER_ID" => Some("*".into()),
        "PM_VERIFY_QUARANTINE_TOKEN" => Some(quarantine_secret.into()),
        "PM_MULTI_MERGE_TOKEN" => Some(multi_merge_token.into()),
        "PM_MULTI_MERGE_RECEIPT_KEY" => Some(multi_merge_receipt_key.into()),
        "PM_MULTI_MERGE_FALLBACK_RECEIPT_KEYS" => Some(multi_merge_fallback_key.into()),
        _ => None,
    })
    .unwrap();

    let compact = format!("{cfg:?}");
    let pretty = format!("{cfg:#?}");
    let token_dbg = format!("{:?}", cfg.member_tokens[0]);

    for rendered in [&compact, &pretty, &token_dbg] {
        for secret in [
            db_secret,
            "db.internal",
            host_secret,
            member_secret_a,
            member_secret_b,
            github_secret,
            verify_submit_secret,
            verify_receipt_secret,
            verify_fallback_secret,
            quarantine_secret,
            multi_merge_token,
            multi_merge_receipt_key,
            multi_merge_fallback_key,
        ] {
            assert!(
                !rendered.contains(secret),
                "Debug output leaked sensitive value {secret:?}: {rendered}"
            );
        }
    }

    assert!(compact.contains("[REDACTED]"));
    assert!(compact.contains("Ada"));
    assert!(compact.contains("gh-client-public-id"));
    assert!(token_dbg.contains("Ada"));
    assert!(token_dbg.contains("[REDACTED]"));
}

#[test]
fn release_metadata_env_vars_and_release_file_sanitize_and_respect_precedence() {
    let dir = std::env::temp_dir().join(format!("pm-host-release-cfg-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let kv_file = dir.join("pm-host.release");
    std::fs::write(
        &kv_file,
        "sha=AE3E4BF61234567890ABCDEF1234567890ABCDEF\n\
         deployed_at=20261220T082735Z\n\
         binary=/opt/proofmesh/bin/pm-host-ae3e4bf61234-20261220T082735Z\n",
    )
    .unwrap();

    // Reads commit and normalized deployed_at from PROOFMESH_RELEASE_FILE.
    let from_file = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_RELEASE_FILE" => Some(kv_file.to_str().unwrap().into()),
        "PROOFMESH_INSTALLER_ORIGIN" => Some("https://proofmesh.atan2.cc/".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        from_file.build_commit.as_deref(),
        Some("ae3e4bf61234567890abcdef1234567890abcdef")
    );
    assert_eq!(
        from_file.deployed_at.as_deref(),
        Some("2026-12-20T08:27:35Z")
    );
    assert_eq!(
        from_file.installer_origin.as_deref(),
        Some("https://proofmesh.atan2.cc")
    );

    // Explicit env vars override PROOFMESH_RELEASE_FILE.
    let overridden = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_RELEASE_FILE" => Some(kv_file.to_str().unwrap().into()),
        "PROOFMESH_BUILD_COMMIT" => Some("1111111222222233333334444444555555566666".into()),
        "PROOFMESH_DEPLOYED_AT" => Some("2026-12-21T01:02:03Z".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        overridden.build_commit.as_deref(),
        Some("1111111222222233333334444444555555566666")
    );
    assert_eq!(
        overridden.deployed_at.as_deref(),
        Some("2026-12-21T01:02:03Z")
    );

    // Invalid/secret metadata values are dropped instead of stored or echoed.
    let sanitized = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_BUILD_COMMIT" => Some("postgresql://user:secret@db/proofmesh".into()),
        "PROOFMESH_DEPLOYED_AT" => Some("Bearer pm_secret_token".into()),
        "PROOFMESH_INSTALLER_ORIGIN" => Some("https://user:pass@evil.example/path".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(sanitized.build_commit, None);
    assert_eq!(sanitized.deployed_at, None);
    assert_eq!(sanitized.installer_origin, None);

    // Relative PROOFMESH_RELEASE_FILE is rejected.
    let rel = HostConfig::from_lookup(|key| match key {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_RELEASE_FILE" => Some("relative/pm-host.release".into()),
        _ => None,
    });
    assert!(rel.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn process_release_discovery_prefers_compiled_commit_and_ignores_stale_marker() {
    let dir = std::env::temp_dir().join(format!("pm-host-release-proc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let bin_dir = dir.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    let new_sha = "ae3e4bf61234567890abcdef1234567890abcdef";
    let old_sha = "2ba383df99999999999999999999999999999999";
    let staged_exe = bin_dir.join("pm-host-ae3e4bf61234-20261220T082735Z");

    // Stale pm-host.release from the previous deploy must not override the
    // running binary's compiled commit or filename timestamp.
    std::fs::write(
        bin_dir.join("pm-host.release"),
        format!("sha={old_sha}\ndeployed_at=20261220T063512Z\n"),
    )
    .unwrap();
    let (commit, deployed_at) =
        release::resolve_process_release_metadata(Some(new_sha), Some(&staged_exe), None, None);
    assert_eq!(commit.as_deref(), Some(new_sha));
    assert_eq!(deployed_at.as_deref(), Some("2026-12-20T08:27:35Z"));

    // Matching pm-host.release supplies deployed_at and upgrades a short commit.
    std::fs::write(
        bin_dir.join("pm-host.release"),
        format!("sha={new_sha}\ndeployed_at=2026-12-20T09:00:00Z\n"),
    )
    .unwrap();
    let (commit, deployed_at) = release::resolve_process_release_metadata(
        Some("ae3e4bf61234"),
        Some(&staged_exe),
        None,
        None,
    );
    assert_eq!(commit.as_deref(), Some(new_sha));
    assert_eq!(deployed_at.as_deref(), Some("2026-12-20T09:00:00Z"));

    // Production layout (`../release.json`) resolves engine SHA when marker is absent.
    std::fs::remove_file(bin_dir.join("pm-host.release")).unwrap();
    std::fs::write(
        dir.join("release.json"),
        format!(r#"{{"engine":"{new_sha}","deployed_at":"2026-12-20T10:11:12Z"}}"#),
    )
    .unwrap();
    let prod_exe = bin_dir.join("pm-host");
    let (commit, deployed_at) =
        release::resolve_process_release_metadata(None, Some(&prod_exe), None, None);
    assert_eq!(commit.as_deref(), Some(new_sha));
    assert_eq!(deployed_at.as_deref(), Some("2026-12-20T10:11:12Z"));

    let _ = std::fs::remove_dir_all(&dir);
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
fn static_token_parse_errors_never_leak_raw_secrets() {
    let raw_secret = "pmt_super_secret_should_not_appear_in_error_12345";
    for bad in [
        format!("Ada:{raw_secret}:unknown_role"),
        format!("Ada:{raw_secret}:"),
        raw_secret.to_string(),
        format!(":{raw_secret}:prover"),
    ] {
        let err = HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_MEMBER_TOKENS" => Some(bad.clone()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            !err.contains(raw_secret),
            "parse_member_tokens error leaked secret: {err}"
        );
    }

    for bad_json in [
        format!(r#"{{"{raw_secret}": 123}}"#),
        format!(r#"{{"{raw_secret}": {{}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "Ada"}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "-bad", "roles": ["prover"]}}}}"#),
        format!(r#"{{"{raw_secret}": {{"member_id": "Ada", "roles": ["bogus"]}}}}"#),
    ] {
        let err = HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_TOKENS" => Some(bad_json.clone()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            !err.contains(raw_secret),
            "parse_python_tokens error leaked secret: {err}"
        );
    }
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
fn dispatch_guard_ttl_env_parsing_supports_default_manual_override_and_bounds() {
    let parse = |raw: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_DISPATCH_GUARD_TTL_SECS" => raw.map(str::to_owned),
            _ => None,
        })
    };

    assert_eq!(
        parse(None).unwrap().dispatch_guard_ttl,
        Some(Duration::from_secs(1800))
    );
    assert_eq!(
        parse(Some("   ")).unwrap().dispatch_guard_ttl,
        Some(Duration::from_secs(1800))
    );
    assert_eq!(parse(Some("0")).unwrap().dispatch_guard_ttl, None);
    assert_eq!(
        parse(Some("60")).unwrap().dispatch_guard_ttl,
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        parse(Some("86400")).unwrap().dispatch_guard_ttl,
        Some(Duration::from_secs(86_400))
    );
    for invalid in ["1", "59", "86401", "-1", "abc"] {
        assert!(
            parse(Some(invalid)).is_err(),
            "expected invalid PROOFMESH_RUST_DISPATCH_GUARD_TTL_SECS={invalid:?} to fail"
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

#[test]
fn installer_metadata_uses_explicit_channel_and_staging_build_origin() {
    let staging = Some("https://staging.example.invalid");
    assert_eq!(
        resolve_installer_metadata(None, None, staging).unwrap(),
        (
            Some("https://staging.example.invalid".into()),
            Some("dev".into())
        )
    );
    assert!(
        resolve_installer_metadata(Some("https://old.example.invalid".into()), None, staging)
            .is_err()
    );
    assert!(resolve_installer_metadata(None, Some("stable".into()), staging).is_err());
    assert_eq!(
        resolve_installer_metadata(
            Some("https://staging.example.invalid/".into()),
            Some("dev".into()),
            staging
        )
        .unwrap(),
        resolve_installer_metadata(None, None, staging).unwrap()
    );
    assert_eq!(
        resolve_installer_metadata(
            Some("http://local.example:8787".into()),
            Some("stable".into()),
            None
        )
        .unwrap(),
        (
            Some("http://local.example:8787".into()),
            Some("stable".into())
        )
    );
    assert_eq!(
        resolve_installer_metadata(None, None, None).unwrap(),
        (None, None)
    );
    assert!(resolve_installer_metadata(None, Some("unknown".into()), None).is_err());
}

#[test]
fn lease_reclaim_cooldown_defaults_to_five_minutes_and_accepts_zero() {
    let parse = |value: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_HOST_TOKEN" => Some("host-key".into()),
            "PROOFMESH_RUST_LEASE_RECLAIM_COOLDOWN_SECS" => value.map(str::to_owned),
            _ => None,
        })
        .map(|config| config.lease_reclaim_cooldown_secs)
    };
    assert_eq!(parse(None).unwrap(), 300);
    assert_eq!(parse(Some("0")).unwrap(), 0);
    assert_eq!(parse(Some(" 75 ")).unwrap(), 75);
    for value in ["-1", "0.5", "4294967296", "NaN", ""] {
        assert!(parse(Some(value))
            .unwrap_err()
            .contains("LEASE_RECLAIM_COOLDOWN"));
    }
}

#[test]
fn lease_preemption_is_safe_by_default_and_has_configured_windows() {
    let parse =
        |enabled: Option<&str>, hold: Option<&str>, grace: Option<&str>, claim: Option<&str>| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
                "PROOFMESH_RUST_HOST_TOKEN" => Some("host-key".into()),
                "PROOFMESH_RUST_LEASE_PREEMPTION_ENABLED" => enabled.map(str::to_owned),
                "PROOFMESH_RUST_LEASE_PREEMPTION_HOLD_THRESHOLD_SECS" => hold.map(str::to_owned),
                "PROOFMESH_RUST_LEASE_PREEMPTION_GRACE_SECS" => grace.map(str::to_owned),
                "PROOFMESH_RUST_LEASE_PREEMPTION_CLAIM_WINDOW_SECS" => claim.map(str::to_owned),
                _ => None,
            })
            .and_then(|config| crate::wiring::load_mcp_config(&config))
            .map(|config| {
                (
                    config.lease_preemption_enabled,
                    config.lease_preemption_hold_threshold_seconds,
                    config.lease_preemption_grace_seconds,
                    config.lease_preemption_claim_window_seconds,
                )
            })
        };
    assert_eq!(
        parse(None, None, None, None).unwrap(),
        (false, 3600., 1800., 1800.)
    );
    assert_eq!(
        parse(Some("true"), Some("7200"), Some("600"), Some("900")).unwrap(),
        (true, 7200., 600., 900.)
    );
    assert!(parse(None, Some("0"), None, None).is_err());
    assert!(parse(None, None, Some("86401"), None).is_err());
}

#[test]
fn active_lease_limits_are_independent_positive_integers() {
    let parse = |member: Option<&str>, planner: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_HOST_TOKEN" => Some("host-key".into()),
            "PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_MEMBER" => member.map(str::to_owned),
            "PROOFMESH_RUST_MAX_ACTIVE_LEASES_PER_PLANNER" => planner.map(str::to_owned),
            _ => None,
        })
        .and_then(|config| crate::wiring::load_mcp_config(&config))
        .map(|config| {
            (
                config.max_active_leases_per_member,
                config.max_active_leases_per_planner,
            )
        })
    };
    assert_eq!(parse(None, None).unwrap(), (Some(4), 16));
    assert_eq!(parse(Some(" 2 "), Some(" ")).unwrap(), (Some(2), 16));
    assert_eq!(parse(None, Some(" 9 ")).unwrap(), (Some(4), 9));
    for value in ["0", "-1", "1.5", "9223372036854775808", "NaN"] {
        assert!(parse(None, Some(value))
            .unwrap_err()
            .contains("MAX_ACTIVE_LEASES_PER_PLANNER"));
        assert!(parse(Some(value), None)
            .unwrap_err()
            .contains("MAX_ACTIVE_LEASES_PER_MEMBER"));
    }
}

#[test]
fn early_release_is_opt_in() {
    for (raw, enabled) in [(None, false), (Some("0"), false), (Some("1"), true)] {
        let host = HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_HOST_TOKEN" => Some("host-key".into()),
            "PROOFMESH_RUST_RELEASE_AFTER_SUBMIT" => raw.map(str::to_owned),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            crate::wiring::load_mcp_config(&host)
                .unwrap()
                .release_after_submit,
            enabled
        );
    }
}

#[test]
fn scoring_mode_defaults_to_legacy_and_accepts_only_known_values() {
    let parse = |mode: Option<&str>| {
        HostConfig::from_lookup(|name| match name {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_SCORING_MODE" => mode.map(str::to_owned),
            _ => None,
        })
    };
    use pm_service::points::ScoringMode;
    assert_eq!(parse(None).unwrap().scoring_mode, ScoringMode::Legacy);
    assert_eq!(
        parse(Some("microservice")).unwrap().scoring_mode,
        ScoringMode::Microservice
    );
    assert!(parse(Some("dynamic"))
        .unwrap_err()
        .contains("PROOFMESH_SCORING_MODE"));
}
