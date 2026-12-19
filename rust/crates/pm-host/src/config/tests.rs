use pm_router::TrafficMode;

use super::*;

#[test]
fn retired_routes_do_not_change_the_configured_takeover_set() {
    for source in ["PROOFMESH_RUST_ROUTES", "PROOFMESH_RUST_TAKEOVER"] {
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
