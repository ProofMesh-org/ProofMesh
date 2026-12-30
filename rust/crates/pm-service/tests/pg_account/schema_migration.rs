#[tokio::test]
async fn schema_migration_checksum_matches_python_and_detects_drift() {
    let Some((pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let def1 = MigrationDefinition {
        version: 1,
        name: "verifier-hot-partial-indexes".into(),
        sql: "CREATE INDEX IF NOT EXISTS x ON y(z);".into(),
    };
    let def2 = MigrationDefinition {
        version: 2,
        name: "verifier-admission-tiers".into(),
        sql: "ALTER TABLE verifier_admissions DROP COLUMN IF EXISTS image;".into(),
    };
    let c1 = migration_checksum(&def1.name, &def1.sql);

    sqlx::query("DELETE FROM schema_migrations")
        .execute(pool.pool())
        .await
        .unwrap();
    for (version, name, applied_at, checksum) in [
        (0_i32, SCHEMA_MIGRATION_BASELINE_NAME, 10.0_f64, ""),
        (1, def1.name.as_str(), 11.0, c1.as_str()),
        // Pre-checksum build recorded empty checksum for version 2
        (2, def2.name.as_str(), 12.0, ""),
        // Future version (downgrade-compatible)
        (9, "future-migration", 20.0, "deadbeef"),
    ] {
        sqlx::query(
            "INSERT INTO schema_migrations (version, name, applied_at, checksum) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(version)
        .bind(name)
        .bind(applied_at)
        .bind(checksum)
        .execute(pool.pool())
        .await
        .unwrap();
    }

    let svc = SchemaMigrationService::new(repo);
    let report = svc
        .verify_startup_migrations(&[def1.clone(), def2.clone()], true)
        .await
        .unwrap();
    assert!(report.baseline_recorded);
    assert_eq!(report.highest_version, 9);
    assert_eq!(report.adopted_checksums, vec![2]);
    assert_eq!(report.ahead_versions, vec![9]);
    assert!(report.missing_versions.is_empty());

    // Now tamper with def2 SQL -> must fail fast with Conflict
    let mut tampered = def2;
    tampered.sql = "ALTER TABLE verifier_admissions ADD COLUMN oops INT;".into();
    let err = svc
        .verify_startup_migrations(&[def1, tampered], true)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Conflict(_)));
    assert!(err.to_string().contains("version 2"));
    cleanup.finish().await;
}
