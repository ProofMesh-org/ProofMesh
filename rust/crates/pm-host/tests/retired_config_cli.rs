//! Real CLI checks for retired-key and invalid UTF-8 fail-closed behaviour on
//! `--replay-events` and `--check-migrations`. Every case must be rejected by
//! configuration validation before any database connection is attempted.

#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::{Command, Output};

// Port 9 is never expected to host PostgreSQL; tests below also assert that
// failure occurs before the connection step.
const UNUSED_DSN: &str = "postgresql://127.0.0.1:9/unused_config_test";

fn run_cli(args: &[&str], envs: &[(&str, &OsStr)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pm-host"));
    command
        .env_clear()
        .env("PROOFMESH_DATABASE_URL", UNUSED_DSN)
        .args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("spawn pm-host")
}

#[test]
fn replay_events_retired_db_schema_keeps_migration_hint() {
    let non_utf8 = OsStr::from_bytes(&[b'x', 0xff]);
    let cases: Vec<Vec<(&str, &OsStr)>> = vec![
        vec![("PROOFMESH_DB_SCHEMA", OsStr::new("tenant_legacy"))],
        vec![("PROOFMESH_DB_SCHEMA", OsStr::new(""))],
        vec![
            ("PROOFMESH_DB_SCHEMA", OsStr::new("tenant_rust")),
            ("PROOFMESH_RUST_PG_SCHEMA", OsStr::new("tenant_rust")),
        ],
        vec![("PROOFMESH_DB_SCHEMA", non_utf8)],
    ];
    for envs in cases {
        let output = run_cli(
            &["--replay-events", "cursor", "0", "10", "/unused-replay-out"],
            &envs,
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected exit 1 for {envs:?}"
        );
        let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
        assert!(
            stderr.contains("invalid PostgreSQL replay configuration"),
            "{stderr}"
        );
        assert!(stderr.contains("PROOFMESH_DB_SCHEMA"), "{stderr}");
        assert!(stderr.contains("PROOFMESH_RUST_PG_SCHEMA"), "{stderr}");
        assert!(
            !stderr.contains("replay database unavailable"),
            "must fail before connecting to PostgreSQL: {stderr}"
        );
        assert!(
            !stderr.contains("postgresql://") && !stderr.contains("unused_config_test"),
            "error must not leak the DSN: {stderr}"
        );
    }
}

#[test]
fn replay_events_preserves_other_pool_config_details() {
    let output = run_cli(
        &[
            "--replay-events",
            "source-ms",
            "1",
            "2",
            "/unused-replay-out",
        ],
        &[(
            "PROOFMESH_RUST_PG_MAX_CONNECTIONS",
            OsStr::new("not-a-number"),
        )],
    );
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(
        stderr.contains(
            "invalid PostgreSQL replay configuration: invalid PROOFMESH_RUST_PG_MAX_CONNECTIONS"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("replay database unavailable") && !stderr.contains("postgresql://"),
        "must fail in pool_config without connecting or leaking DSN: {stderr}"
    );
}

#[test]
fn check_migrations_rejects_non_utf8_route_and_capability_values() {
    let non_utf8 = OsStr::from_bytes(&[0xff, 0xfe]);
    for legacy in ["PROOFMESH_RUST_ROUTES", "PROOFMESH_RUST_TAKEOVER"] {
        let output = run_cli(&["--check-migrations"], &[(legacy, non_utf8)]);
        assert_eq!(output.status.code(), Some(1), "{legacy}");
        let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
        assert!(
            stderr.contains("configuration error:") && stderr.contains(legacy),
            "{stderr}"
        );
        assert!(stderr.contains("PROOFMESH_CAPABILITIES"), "{stderr}");
    }

    let output = run_cli(
        &["--check-migrations"],
        &[("PROOFMESH_CAPABILITIES", non_utf8)],
    );
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(
        stderr.contains("configuration error: PROOFMESH_CAPABILITIES is empty"),
        "non-UTF-8 CAPABILITIES must fail as empty rather than defaulting to core-read: {stderr}"
    );
}
