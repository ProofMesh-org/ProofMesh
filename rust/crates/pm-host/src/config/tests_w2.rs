//! Wave 2 (`PR-W2-01`) unit tests for `C-050` (consolidated PG/observability
//! config) and `C-067` (fail-closed `PROOFMESH_OPEN_REGISTRATION`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use super::observability::ObservabilityConfig;
use super::pg::PgEnvConfig;
use super::*;
use crate::checkpoint_sink::CheckpointSinkConfig;
use crate::migrate_cli::MigrationConfig;

fn parse_host(values: &BTreeMap<&str, &str>) -> Result<HostConfig, String> {
    HostConfig::from_lookup(|key| values.get(key).map(|v| (*v).to_owned()))
}

#[test]
fn open_registration_defaults_false_even_for_official_origins() {
    for origin in [
        "https://proofmesh.goldbach.tech",
        "https://proofmesh.atan2.cc",
        "https://proofmesh.example",
    ] {
        let cfg = parse_host(&BTreeMap::from([
            ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
            ("PROOFMESH_ORIGIN", origin),
            ("PROOFMESH_RUST_GITHUB_LOGIN", "true"),
        ]))
        .expect("host config with official origin should parse");
        assert!(
            !cfg.open_registration,
            "PROOFMESH_OPEN_REGISTRATION must default fail-closed to false for {origin}"
        );
    }

    for truthy in ["1", "true", "TRUE", "yes", "on"] {
        let cfg = parse_host(&BTreeMap::from([
            ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
            ("PROOFMESH_OPEN_REGISTRATION", truthy),
        ]))
        .unwrap();
        assert!(cfg.open_registration, "expected {truthy:?} -> true");
    }

    for falsy in ["", "   ", "0", "false", "FALSE", "no", "off"] {
        let cfg = parse_host(&BTreeMap::from([
            ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
            ("PROOFMESH_OPEN_REGISTRATION", falsy),
        ]))
        .unwrap();
        assert!(!cfg.open_registration, "expected {falsy:?} -> false");
    }

    for invalid in ["maybe", "2", "enabled"] {
        let err = parse_host(&BTreeMap::from([
            ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
            ("PROOFMESH_OPEN_REGISTRATION", invalid),
        ]))
        .unwrap_err();
        assert!(
            err.contains("PROOFMESH_OPEN_REGISTRATION"),
            "unexpected error for {invalid:?}: {err}"
        );
    }
}

#[test]
fn pg_env_config_database_url_fallback_and_conflict() {
    let fallback_map = BTreeMap::from([("DATABASE_URL", "postgres://localhost/fallback_db")]);
    let host_cfg = parse_host(&fallback_map).expect("HostConfig accepts DATABASE_URL fallback");
    assert_eq!(
        host_cfg.database_url.as_deref(),
        Some("postgres://localhost/fallback_db")
    );
    let mig_cfg = MigrationConfig::from_lookup(|k| fallback_map.get(k).map(|v| (*v).to_owned()))
        .expect("MigrationConfig accepts DATABASE_URL fallback");
    assert_eq!(mig_cfg.pool.dsn, "postgres://localhost/fallback_db");

    // Matching primary + fallback succeeds uniformly.
    let same = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/same"),
        ("DATABASE_URL", "postgres://localhost/same"),
    ]);
    assert!(parse_host(&same).is_ok());
    assert!(MigrationConfig::from_lookup(|k| same.get(k).map(|v| (*v).to_owned())).is_ok());

    // Conflicting primary + fallback fails closed across all entrypoints.
    let conflict = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/a"),
        ("DATABASE_URL", "postgres://localhost/b"),
    ]);
    assert!(parse_host(&conflict)
        .unwrap_err()
        .contains("conflicting PostgreSQL URLs"));
    assert!(
        MigrationConfig::from_lookup(|k| conflict.get(k).map(|v| (*v).to_owned()))
            .err()
            .expect("conflicting URLs must error")
            .contains("conflicting PostgreSQL URLs")
    );

    // Conflicting schema env vars fail closed uniformly.
    let schema_conflict = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/a"),
        ("PROOFMESH_RUST_PG_SCHEMA", "alpha"),
        ("PROOFMESH_DB_SCHEMA", "beta"),
    ]);
    assert!(parse_host(&schema_conflict)
        .unwrap_err()
        .contains("conflicting PostgreSQL schemas"));
    assert!(
        PgEnvConfig::from_lookup(|k| schema_conflict.get(k).map(|v| (*v).to_owned()))
            .unwrap_err()
            .contains("conflicting PostgreSQL schemas")
    );
}

#[test]
fn pg_statement_timeout_zero_and_blank_map_to_none_and_overflow_errors() {
    for raw in ["", "   ", "0"] {
        let map = BTreeMap::from([
            ("PROOFMESH_DATABASE_URL", "postgres://localhost/db"),
            ("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS", raw),
        ]);
        let host = parse_host(&map).expect("0/blank timeout should succeed");
        assert_eq!(
            host.pg_statement_timeout, None,
            "HostConfig should keep PG server default for {raw:?}"
        );
        let mig = MigrationConfig::from_lookup(|k| map.get(k).map(|v| (*v).to_owned()))
            .expect("MigrationConfig should accept 0/blank timeout");
        assert_eq!(
            mig.pool.statement_timeout, None,
            "MigrationConfig should keep PG server default for {raw:?}"
        );
    }

    let valid = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/db"),
        ("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS", "500"),
    ]);
    assert_eq!(
        parse_host(&valid).unwrap().pg_statement_timeout,
        Some(Duration::from_millis(500))
    );
    assert_eq!(
        MigrationConfig::from_lookup(|k| valid.get(k).map(|v| (*v).to_owned()))
            .unwrap()
            .pool
            .statement_timeout,
        Some(Duration::from_millis(500))
    );

    let overflow = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/db"),
        ("PROOFMESH_RUST_PG_STATEMENT_TIMEOUT_MS", "2147483648"),
    ]);
    assert!(parse_host(&overflow)
        .unwrap_err()
        .contains("exceeds PostgreSQL millisecond range"));
    assert!(
        MigrationConfig::from_lookup(|k| overflow.get(k).map(|v| (*v).to_owned()))
            .err()
            .expect("timeout overflow must error")
            .contains("exceeds PostgreSQL millisecond range")
    );
}

#[test]
fn observability_config_validates_event_consumer_archive_and_budget() {
    // Event consumer without archive dir fails closed.
    let missing_dir = BTreeMap::from([("PROOFMESH_EVENT_CONSUMER", "1")]);
    assert!(
        ObservabilityConfig::from_lookup(|k| missing_dir.get(k).map(|v| (*v).to_owned()))
            .unwrap_err()
            .contains("PROOFMESH_ARCHIVE_DIR")
    );

    // Non-0/1 event consumer fails closed.
    let bad_consumer = BTreeMap::from([
        ("PROOFMESH_EVENT_CONSUMER", "true"),
        ("PROOFMESH_ARCHIVE_DIR", "/tmp/pm-archive"),
    ]);
    assert!(
        ObservabilityConfig::from_lookup(|k| bad_consumer.get(k).map(|v| (*v).to_owned()))
            .unwrap_err()
            .contains("PROOFMESH_EVENT_CONSUMER")
    );

    // Non-numeric archive budget fails closed.
    let bad_budget = BTreeMap::from([("PROOFMESH_ARCHIVE_BUDGET_BYTES", "not-a-number")]);
    assert!(
        ObservabilityConfig::from_lookup(|k| bad_budget.get(k).map(|v| (*v).to_owned()))
            .unwrap_err()
            .contains("PROOFMESH_ARCHIVE_BUDGET_BYTES")
    );

    // Valid full configuration flows cleanly into CheckpointSinkConfig.
    let ok_map = BTreeMap::from([
        ("PROOFMESH_CHECKPOINT_LOG", "1"),
        ("PROOFMESH_CHECKPOINT_LOG_PATH", "/tmp/pm-ckpt.jsonl"),
        ("PROOFMESH_CHECKPOINT_SLOW_MS", "350"),
        ("PROOFMESH_ARCHIVE_DIR", "/tmp/pm-archive"),
        ("PROOFMESH_ARCHIVE_BUDGET_BYTES", "8192"),
        ("PROOFMESH_EVENT_CONSUMER", "1"),
    ]);
    let obs =
        ObservabilityConfig::from_lookup(|k| ok_map.get(k).map(|v| (*v).to_owned())).unwrap();
    assert!(obs.checkpoint_enabled);
    assert_eq!(obs.checkpoint_path, Some(PathBuf::from("/tmp/pm-ckpt.jsonl")));
    assert_eq!(obs.checkpoint_slow_ms, 350.0);
    assert_eq!(obs.archive_dir, Some(PathBuf::from("/tmp/pm-archive")));
    assert_eq!(obs.archive_budget_bytes, Some(8192));
    assert!(obs.event_consumer_enabled);

    let sink = CheckpointSinkConfig::from_observability(&obs);
    assert!(sink.enabled);
    assert_eq!(sink.path, Some(PathBuf::from("/tmp/pm-ckpt.jsonl")));
    assert_eq!(sink.slow_ms, 350.0);
    assert_eq!(sink.archive_dir, Some(PathBuf::from("/tmp/pm-archive")));
    assert_eq!(sink.archive_budget, Some(8192));
}

#[test]
fn runner_lanes_and_l1_glue_enforce_unified_conflict_and_scope_checks() {
    let mut values = BTreeMap::from([
        ("PROOFMESH_DATABASE_URL", "postgres://localhost/unused"),
        ("PROOFMESH_CAPABILITIES", "projects"),
        ("PM_VERIFY_DELIVERY_LANES", "L1_GLUE"),
        ("PM_VERIFY_L1_GLUE_PROJECT_ID", "alpha"),
        ("PM_VERIFY_L1_GLUE_ENVIRONMENT", "lean436:l1-glue"),
        ("PM_VERIFY_L1_GLUE_URL", "http://127.0.0.1:8911"),
        ("PM_VERIFY_L1_GLUE_WORKER_ID", "glue-worker-1"),
        (
            "PM_VERIFY_L1_GLUE_SUBMIT_TOKEN",
            "submit-glue-0123456789012345678901",
        ),
        (
            "PM_VERIFY_L1_GLUE_RECEIPT_KEY",
            "receipt-glue-012345678901234567890",
        ),
        ("PM_VERIFY_RUNNER_LANES", "LAB_A"),
        ("PM_VERIFY_LAB_A_CAPABILITY", "sample:holdout-check"),
        ("PM_VERIFY_LAB_A_PROJECT_ID", "alpha"),
        ("PM_VERIFY_LAB_A_ENVIRONMENT", "sample-env-1"),
        ("PM_VERIFY_LAB_A_URL", "http://127.0.0.1:8912"),
        ("PM_VERIFY_LAB_A_WORKER_ID", "runner-worker-1"),
        (
            "PM_VERIFY_LAB_A_SUBMIT_TOKEN",
            "submit-runner-01234567890123456789",
        ),
        (
            "PM_VERIFY_LAB_A_RECEIPT_KEY",
            "receipt-runner-0123456789012345678",
        ),
    ]);

    let ok = parse_host(&values).expect("L1_GLUE + runner lane should parse");
    assert_eq!(ok.delivery_verifiers.len(), 2);
    assert_eq!(
        ok.delivery_verifiers[0]
            .1
            .trusted
            .as_ref()
            .unwrap()
            .capability,
        "lean4:l1-glue"
    );
    assert_eq!(
        ok.delivery_verifiers[1]
            .1
            .trusted
            .as_ref()
            .unwrap()
            .capability,
        "sample:holdout-check"
    );

    // Reject lean4:* capability in PM_VERIFY_RUNNER_LANES.
    let mut lean_in_runner = values.clone();
    lean_in_runner.insert("PM_VERIFY_LAB_A_CAPABILITY", "lean4:l2");
    assert!(parse_host(&lean_in_runner).is_err());

    // Reject wildcard worker in runner lane.
    let mut wildcard_runner = values.clone();
    wildcard_runner.insert("PM_VERIFY_LAB_A_WORKER_ID", "*");
    assert!(parse_host(&wildcard_runner).is_err());

    // Reject URL / worker / secret reuse between Lean delivery lane and runner lane.
    for key in ["URL", "WORKER_ID", "SUBMIT_TOKEN", "RECEIPT_KEY"] {
        let mut dup = values.clone();
        let reused = values[format!("PM_VERIFY_L1_GLUE_{key}").as_str()];
        dup.insert(
            match key {
                "URL" => "PM_VERIFY_LAB_A_URL",
                "WORKER_ID" => "PM_VERIFY_LAB_A_WORKER_ID",
                "SUBMIT_TOKEN" => "PM_VERIFY_LAB_A_SUBMIT_TOKEN",
                _ => "PM_VERIFY_LAB_A_RECEIPT_KEY",
            },
            reused,
        );
        assert!(parse_host(&dup).is_err(), "expected collision on {key}");
    }

    // Reject duplicate (project, capability) across two runner lanes.
    let mut dup_cap = values.clone();
    dup_cap.insert("PM_VERIFY_RUNNER_LANES", "LAB_A,LAB_B");
    dup_cap.extend([
        ("PM_VERIFY_LAB_B_CAPABILITY", "sample:holdout-check"),
        ("PM_VERIFY_LAB_B_PROJECT_ID", "alpha"),
        ("PM_VERIFY_LAB_B_ENVIRONMENT", "sample-env-2"),
        ("PM_VERIFY_LAB_B_URL", "http://127.0.0.1:8913"),
        ("PM_VERIFY_LAB_B_WORKER_ID", "runner-worker-2"),
        (
            "PM_VERIFY_LAB_B_SUBMIT_TOKEN",
            "submit-runner2-0123456789012345678",
        ),
        (
            "PM_VERIFY_LAB_B_RECEIPT_KEY",
            "receipt-runner2-012345678901234567",
        ),
    ]);
    assert!(parse_host(&dup_cap).is_err());

    // Reject runner lane overlapping primary verifier capability.
    values.extend([
        ("PM_VERIFY_URL", "http://127.0.0.1:8914"),
        ("PM_VERIFY_CAPABILITY", "sample:holdout-check"),
        ("PM_VERIFY_ENVIRONMENT", "sample-env-global"),
        ("PM_VERIFY_WORKER_ID", "global-runner"),
        (
            "PM_VERIFY_SUBMIT_TOKEN",
            "submit-global-01234567890123456789",
        ),
        (
            "PM_VERIFY_RECEIPT_KEY",
            "receipt-global-0123456789012345678",
        ),
    ]);
    assert!(parse_host(&values).is_err());
}
