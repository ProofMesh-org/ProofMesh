use super::*;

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
