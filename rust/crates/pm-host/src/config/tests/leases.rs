use super::*;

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
