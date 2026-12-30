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
