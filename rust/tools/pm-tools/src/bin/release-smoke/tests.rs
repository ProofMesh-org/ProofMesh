use super::health::{target, validate_health_report};
use super::image::{check_bundle_info, check_version};

#[test]
fn restricts_cleartext_and_rejects_ambiguous_targets() {
    for good in [
        "https://host.example/path",
        "http://localhost:7777",
        "http://127.0.0.1/root",
        "http://[::1]:4444",
    ] {
        assert!(target(good).is_ok());
    }
    for bad in [
        "http://example.test",
        "https://user@host.test",
        "https://@host.test",
        "https://host.test/path?q=1",
        "https://host.test/#frag",
        "http://127.0.0.1\\@example.test",
        "http://2130706433",
        "http://localhost.evil.test",
        "ftp://host.test",
    ] {
        assert!(target(bad).is_err());
    }
}

#[test]
fn validates_version_and_bundle_info_contract() {
    assert_eq!(check_version(b"0.1.0\n").unwrap(), "0.1.0");
    for bad in [
        &b""[..],
        &b"\n"[..],
        &b"0.1.0\nextra\n"[..],
        &b"0.1\x07"[..],
    ] {
        assert!(check_version(bad).is_err());
    }
    let sha = "a".repeat(64);
    let good = serde_json::json!({
        "schema": 2,
        "artifact": "pm-worker",
        "worker_version": "0.1.0",
        "files": {
            "pm-worker": {
                "sha256": sha,
                "size": 1024
            }
        }
    });
    assert!(check_bundle_info(good.to_string().as_bytes(), "0.1.0").is_ok());
    assert!(check_bundle_info(good.to_string().as_bytes(), "0.2.0").is_err());

    let mut bad_schema = good.clone();
    bad_schema["schema"] = 1.into();
    assert!(check_bundle_info(bad_schema.to_string().as_bytes(), "0.1.0").is_err());

    let mut bad_artifact = good.clone();
    bad_artifact["artifact"] = "other".into();
    assert!(check_bundle_info(bad_artifact.to_string().as_bytes(), "0.1.0").is_err());

    let mut bad_sha = good.clone();
    bad_sha["files"]["pm-worker"]["sha256"] = "not-hex".into();
    assert!(check_bundle_info(bad_sha.to_string().as_bytes(), "0.1.0").is_err());

    let mut bad_size = good;
    bad_size["files"]["pm-worker"]["size"] = 0.into();
    assert!(check_bundle_info(bad_size.to_string().as_bytes(), "0.1.0").is_err());
}

#[test]
fn validates_live_pm_host_health_contract() {
    let live = serde_json::json!({
        "ok": true,
        "version": "4.2.1",
        "api_mode": "headless",
        "database_backend": "postgresql",
        "backend": "lean",
        "verifier_mode": "remote",
        "roles": ["draft_verifier"],
        "role": "draft_verifier",
        "member_id": "smoke",
        "l1_sandbox": "remote",
        "unsafe_host_l1": false,
        "metacognition": false
    });
    assert!(validate_health_report(&live).is_ok());

    for bad in [
        serde_json::json!({"ok": false, "version": "4.2.1", "api_mode": "headless", "database_backend": "postgresql"}),
        serde_json::json!({"ok": true, "version": " ", "api_mode": "headless", "database_backend": "postgresql"}),
        serde_json::json!({"ok": true, "version": "4.2.1"}),
        serde_json::json!({"component": "pm-host", "version": "fixture"}),
    ] {
        assert!(
            validate_health_report(&bad).is_err(),
            "expected invalid health report rejection for {bad}"
        );
    }
}
