use pm_router::TrafficMode;

use super::*;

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
        for old in ["research-closeout", "closeout"] {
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
fn device_flow_requires_a_matching_login_reader() {
    let config = |login: bool| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
            "PROOFMESH_RUST_ROUTES" => Some("github-device".to_owned()),
            "PROOFMESH_GITHUB_CLIENT_ID" | "PROOFMESH_GITHUB_CLIENT_SECRET" => {
                Some("fixture".into())
            }
            "PROOFMESH_RUST_GITHUB_LOGIN" if login => Some("1".into()),
            _ => None,
        })
    };
    assert!(config(false)
        .err()
        .unwrap()
        .contains("PROOFMESH_RUST_GITHUB_LOGIN"));
    let enabled = config(true).unwrap();
    assert!(token_config(&enabled).github_login && runtime_info(&enabled).github_login);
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
fn patrol_interval_is_opt_in_and_bounded() {
    let config = |value: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
            "PROOFMESH_RUST_PATROL_INTERVAL_SECS" => value.map(str::to_owned),
            _ => None,
        })
    };
    assert_eq!(config(None).unwrap().patrol_interval, None);
    assert_eq!(
        config(Some("60")).unwrap().patrol_interval,
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        config(Some("86400")).unwrap().patrol_interval,
        Some(Duration::from_secs(86_400))
    );
    for raw in ["0", "abc", "86401"] {
        let error = config(Some(raw)).expect_err("invalid patrol interval must be rejected");
        assert!(
            error.contains("PROOFMESH_RUST_PATROL_INTERVAL_SECS"),
            "invalid patrol interval must reference PROOFMESH_RUST_PATROL_INTERVAL_SECS"
        );
    }
}

#[test]
fn goldbach_sync_discovery_config_is_opt_in_and_bounded() {
    let config = |interval: Option<&str>, cli: Option<&str>, allow: Option<&str>| {
        HostConfig::from_lookup(|key| match key {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
            "PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS" => interval.map(str::to_owned),
            "PROOFMESH_RUST_GOLDBACH_CLI" => cli.map(str::to_owned),
            "PROOFMESH_RUST_GOLDBACH_SYNC_STAGING_ALLOW" => allow.map(str::to_owned),
            _ => None,
        })
    };
    // Discovery is opt-in: an unset interval leaves the loop unspawned.
    assert_eq!(
        config(None, None, None).unwrap().goldbach_sync_interval,
        None
    );
    assert_eq!(
        config(Some("300"), None, None)
            .unwrap()
            .goldbach_sync_interval,
        Some(Duration::from_secs(300))
    );
    for raw in ["0", "59", "abc", "86401"] {
        let error = config(Some(raw), None, None).expect_err("invalid interval must be rejected");
        assert!(
            error.contains("PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS"),
            "invalid sync interval must reference PROOFMESH_RUST_GOLDBACH_SYNC_INTERVAL_SECS"
        );
    }
    // The CLI must be an absolute path when provided; current_exe is one
    // on every platform.
    assert!(config(None, Some("relative/cli"), None).is_err());
    let exe = std::env::current_exe().unwrap();
    assert_eq!(
        config(None, Some(exe.to_str().unwrap()), None)
            .unwrap()
            .goldbach_cli,
        Some(exe.clone())
    );
    // The staging allow-list parses comma-separated prefixes, dropping blanks.
    assert_eq!(
        config(None, None, Some("L-a-, ,L-b-"))
            .unwrap()
            .goldbach_sync_staging_allow,
        vec!["L-a-".to_string(), "L-b-".to_string()]
    );
    assert!(config(None, None, None)
        .unwrap()
        .goldbach_sync_staging_allow
        .is_empty());
    // The site defaults to the public Goldbach site.
    assert_eq!(
        config(None, None, None).unwrap().goldbach_site,
        "https://www.goldbach.tech"
    );
}

#[test]
fn optional_origin_and_tool_paths_omit_blank_values_and_trim_nonblank_input() {
    let load = |val: &str| {
        HostConfig::from_lookup(|name| match name {
            "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
            "PROOFMESH_RUST_ROUTES" => Some("health".into()),
            "PROOFMESH_ORIGIN"
            | "PROOFMESH_IMPORT_SIGNATURE_INDEX"
            | "PROOFMESH_TOOLKIT_CATALOG" => Some(val.into()),
            _ => None,
        })
        .unwrap()
    };
    let missing = load("  \t ");
    assert_eq!(missing.github_origin, None);
    assert_eq!(missing.signature_index, None);
    assert_eq!(missing.toolkit_catalog, None);
    let supplied = load("  example  ");
    assert_eq!(supplied.github_origin.as_deref(), Some("example"));
    assert_eq!(supplied.signature_index, Some("example".into()));
    assert_eq!(supplied.toolkit_catalog, Some("example".into()));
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
        RouteGroup::Verifiers,
        RouteGroup::Mcp,
        RouteGroup::Planner,
        RouteGroup::Invites,
        RouteGroup::ProverAgents,
        RouteGroup::AdminControl,
        RouteGroup::GitHubDevice,
        RouteGroup::Projects,
        RouteGroup::Patrol,
        RouteGroup::SyncHealth,
        RouteGroup::RefluxCongestion,
        RouteGroup::TaskBreaker,
    ] {
        assert!(
            !cfg.routes.contains(&restricted),
            "minimal startup must not enable {restricted}"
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
        "core includes verifiers -> background tasks on"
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

    let with_goldbach_ops = load("core-read,goldbach-ops").unwrap();
    let mut expected_ops: BTreeSet<RouteGroup> = RouteGroup::CORE_READ.into_iter().collect();
    expected_ops.extend(RouteGroup::GOLDBACH_OPS);
    assert_eq!(with_goldbach_ops.routes, expected_ops);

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
        "PROOFMESH_RUST_TAKEOVER" => Some("invites".into()),
        _ => None,
    })
    .unwrap();
    assert!(cfg.routes.contains(&RouteGroup::Projects));
    assert!(!cfg.routes.contains(&RouteGroup::AdminControl));
    assert!(!cfg.routes.contains(&RouteGroup::Invites));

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
        "PROOFMESH_INSTALLER_ORIGIN" => Some("https://proofmesh.dwknowledge.cloud/".into()),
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
        Some("https://proofmesh.dwknowledge.cloud")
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
    let (commit, deployed_at) = release::resolve_process_release_metadata(
        Some(new_sha),
        Some(&staged_exe),
        None,
        None,
    );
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
