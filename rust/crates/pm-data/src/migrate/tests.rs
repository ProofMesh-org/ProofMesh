use super::*;
use ledger::verify_recorded_checksum;
use pm_domain::SchemaMigrationDefinition;
use std::collections::BTreeMap;

fn sample_bundle() -> SchemaMigrationBundle {
    load_schema_bundle().expect("embedded schema bundle")
}

#[test]
fn embedded_bundle_is_valid_and_complete() {
    let bundle = sample_bundle();
    assert_eq!(bundle.format, SCHEMA_BUNDLE_FORMAT);
    assert_eq!(
        (
            bundle.baseline.version,
            bundle.baseline.name.as_str(),
            bundle.baseline.checksum.as_str()
        ),
        (0, "base-ddl", "")
    );
    // v3.0.0 fingerprints pin both the original migration names and SQL bytes.
    // Later releases may append entries while preserving this prefix.
    let released = &bundle.migrations[..7];
    assert_eq!(
        released
            .iter()
            .map(|m| (m.version, m.checksum.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (
                1,
                "6ea1edd503333d8e8599af50e66f702c3c440377dc35ebd5927cc356e2f2c9d1"
            ),
            (
                2,
                "aaa7d883203e7eedccb98d3a3177defa535d5532aec86a8a3a3967aeed38467c"
            ),
            (
                3,
                "d3196203fb87b9825133d7c4f0b1a434a80b2fe84400778f13df78bd418959d8"
            ),
            (
                4,
                "a459d6d7cd83eaf5cc2a8d9a4ccb9ba4c7926925f94276d1bd3b129da8206cad"
            ),
            (
                5,
                "aeaba6676f2f246a09ffd077d248e82a6f972f30dde34e975385d2bca45b8322"
            ),
            (
                6,
                "859c24958220e9e8ef47e95eaf693913b72077e2220ae9064b7e8a656a810e46"
            ),
            (
                7,
                "ca87a649fbec7a96259fe1f92a17f478fd6ffc1d2a60bbef2616cdb01191e6d5"
            ),
        ]
    );
}

#[test]
fn invalid_bundle_is_rejected() {
    let mut bundle = sample_bundle();
    bundle.migrations[0].checksum = "not-the-real-checksum".into();
    assert!(matches!(
        validate_schema_bundle(&bundle),
        Err(MigrationError::InvalidBundle(_))
    ));
}

#[test]
fn checksums_match_python_algorithm() {
    // Pinned value from proofmesh.migrations.checksum_for.
    assert_eq!(
        migration_checksum("runtime-settings", "SELECT 1;"),
        "43859ddba88c9d3a7e3b91f2dd817a299ea1096695e18c97e5bf36ad991fac43"
    );
}

#[test]
fn drift_error_names_version_and_both_checksums() {
    let bundle = sample_bundle();
    let migration = &bundle.migrations[0];
    let recorded = RecordedMigration {
        name: migration.name.clone(),
        checksum: "stored-checksum".into(),
    };
    let error = verify_recorded_checksum(migration, &recorded).unwrap_err();
    let message = error.to_string();
    assert!(message.contains(&migration.version.to_string()));
    assert!(message.contains("stored-checksum"));
    assert!(message.contains(&migration.checksum));
}

#[test]
fn wave4_drop_migrations_retain_score_ledger_and_base_replay() {
    let bundle = sample_bundle();
    let by_version: BTreeMap<i32, &SchemaMigrationDefinition> =
        bundle.migrations.iter().map(|m| (m.version, m)).collect();

    let m36 = by_version
        .get(&36)
        .expect("migration 36 drop-node-summary-changes");
    assert_eq!(m36.name, "drop-node-summary-changes");
    assert!(m36
        .sql
        .contains("DROP TABLE IF EXISTS node_summary_changes"));

    let m37 = by_version
        .get(&37)
        .expect("migration 37 drop-retired-legacy-tables");
    assert_eq!(m37.name, "drop-retired-legacy-tables");
    for tbl in [
        "failure_evidence",
        "proposal_attempts",
        "submission_attempts",
    ] {
        assert!(
            m37.sql.contains(&format!("DROP TABLE IF EXISTS {tbl}")),
            "migration 37 missing drop for {tbl}"
        );
    }
    assert!(
        !m37.sql.contains("DROP TABLE IF EXISTS failure_aggregates"),
        "failure_aggregates is still queried by planner.rs and nodes/overview.rs"
    );

    let m38 = by_version
        .get(&38)
        .expect("migration 38 drop-archived-outbox-and-exploration-tables");
    assert_eq!(m38.name, "drop-archived-outbox-and-exploration-tables");
    assert!(m38.sql.contains("capture_verification_result"));
    for tbl in [
        "node_event_outbox",
        "exploration_events",
        "exploration_grants",
        "exploration_decisions",
        "explorations",
        "exploration_settings",
    ] {
        assert!(
            m38.sql.contains(&format!("DROP TABLE IF EXISTS {tbl}")),
            "migration 38 missing drop for {tbl}"
        );
    }
    // DEC-07 Option A: strictly retain internal_score_events and its triggers.
    for ver in [36, 37, 38] {
        let sql = &by_version[&ver].sql;
        assert!(
            !sql.contains("DROP TABLE IF EXISTS internal_score_events")
                && !sql.contains("DROP TRIGGER IF EXISTS internal_score_events"),
            "migration {ver} must retain internal_score_events (DEC-07 Option A)"
        );
    }
    // DEC-38 Option A: historical base DDL remains intact for fresh-DB replay.
    for base_table in [
        "CREATE TABLE IF NOT EXISTS node_summary_changes",
        "CREATE TABLE IF NOT EXISTS proposal_attempts",
        "CREATE TABLE IF NOT EXISTS exploration_events",
    ] {
        assert!(
            bundle.base_schema.contains(base_table),
            "base_schema missing historical DDL for fresh-DB replay: {base_table}"
        );
    }
}
