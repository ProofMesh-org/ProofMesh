use super::*;
use pm_router::TrafficMode;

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
