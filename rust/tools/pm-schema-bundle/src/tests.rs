use super::frozen::FROZEN_PUBLISHED_MIGRATIONS;
use super::load_from_dir;
use std::{fs, path::Path};

fn write_fixture(root: &Path) {
    fs::create_dir_all(root.join("migrations")).unwrap();
    fs::write(root.join("base.sql"), "CREATE TABLE t(id INT);\n").unwrap();
    fs::write(root.join("triggers.sql"), "-- triggers\n").unwrap();
    fs::write(root.join("mig_table.sql"), "-- mig_table\n").unwrap();
    fs::write(root.join("mig_upgrade.sql"), "-- mig_upgrade\n").unwrap();
    fs::write(
        root.join("manifest.json"),
        r#"{
  "format": 1,
  "base_schema": ["base.sql"],
  "triggers": "triggers.sql",
  "migration_table_sql": "mig_table.sql",
  "migration_table_upgrade_sql": "mig_upgrade.sql",
  "baseline": { "version": 0, "name": "base-ddl", "checksum": "" }
}"#,
    )
    .unwrap();
}

#[test]
fn discovers_sorted_gap_and_timestamp_versions() {
    let dir = std::env::temp_dir().join(format!(
        "pm-schema-bundle-test-{}-{}",
        std::process::id(),
        1
    ));
    let _ = fs::remove_dir_all(&dir);
    write_fixture(&dir);
    fs::write(
        dir.join("migrations/26122801-task-tree-pages.sql"),
        "SELECT 2;\n",
    )
    .unwrap();
    fs::write(dir.join("migrations/0048-model-tiers.sql"), "SELECT 1;\n").unwrap();

    let loaded = load_from_dir(&dir, false).unwrap();
    let versions: Vec<i32> = loaded.bundle.migrations.iter().map(|m| m.version).collect();
    assert_eq!(versions, vec![48, 26122801]);
    assert_eq!(
        loaded.manifest.migrations[0].sql,
        "migrations/0048-model-tiers.sql"
    );
    assert_eq!(
        loaded.manifest.migrations[1].sql,
        "migrations/26122801-task-tree-pages.sql"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rejects_duplicate_versions_and_malformed_filenames() {
    let dir = std::env::temp_dir().join(format!(
        "pm-schema-bundle-test-{}-{}",
        std::process::id(),
        2
    ));
    let _ = fs::remove_dir_all(&dir);
    write_fixture(&dir);
    fs::write(dir.join("migrations/0048-alpha.sql"), "SELECT 1;\n").unwrap();
    fs::write(dir.join("migrations/48-beta.sql"), "SELECT 2;\n").unwrap();
    let err = load_from_dir(&dir, false).err().unwrap().to_string();
    assert!(err.contains("duplicate migration version 48"), "{err}");

    fs::remove_file(dir.join("migrations/48-beta.sql")).unwrap();
    fs::write(dir.join("migrations/README.txt"), "bad").unwrap();
    let err = load_from_dir(&dir, false).err().unwrap().to_string();
    assert!(err.contains("non-SQL file"), "{err}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn repo_sql_tree_matches_frozen_published_history() {
    let repo_sql = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../proofmesh/schema/sql");
    let loaded = load_from_dir(&repo_sql, true).unwrap();
    assert!(loaded.bundle.migrations.len() >= FROZEN_PUBLISHED_MIGRATIONS.len());
}
