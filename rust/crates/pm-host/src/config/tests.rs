use super::*;

mod credentials;
mod leases;
mod release_metadata;
mod routes;
mod runtime;
mod verifier;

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
    assert!(parse(Some("microservice"))
        .unwrap_err()
        .contains("requires both"));
    let configured = HostConfig::from_lookup(|name| match name {
        "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
        "PROOFMESH_SCORING_MODE" => Some("microservice".into()),
        "PROOFMESH_POINTS_SERVICE_URL" => Some("http://127.0.0.1:8765".into()),
        "PROOFMESH_POINTS_SERVICE_TOKEN" => Some("secret".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(configured.scoring_mode, ScoringMode::Microservice);
    assert!(parse(Some("dynamic"))
        .unwrap_err()
        .contains("PROOFMESH_SCORING_MODE"));
}
