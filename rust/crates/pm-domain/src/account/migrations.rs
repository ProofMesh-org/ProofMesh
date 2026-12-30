//! Schema migration handover contract.

use serde::{Deserialize, Serialize};

/// Baseline version recorded when base DDL is installed. Ordered migrations start at 1.
pub const SCHEMA_MIGRATION_BASELINE_VERSION: i32 = 0;
pub const SCHEMA_MIGRATION_BASELINE_NAME: &str = "base-ddl";
pub const SCHEMA_MIGRATION_BASELINE_CHECKSUM: &str = "";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedMigrationRecord {
    pub version: i32,
    pub name: String,
    pub applied_at: f64,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationDefinition {
    pub version: i32,
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MigrationCheckReport {
    pub baseline_recorded: bool,
    pub highest_version: i32,
    pub recorded: Vec<RecordedMigrationRecord>,
    pub adopted_checksums: Vec<i32>,
    pub ahead_versions: Vec<i32>,
    pub missing_versions: Vec<i32>,
}

/// One ordered migration embedded in the Rust schema bundle.
///
/// `checksum` is the `sha256(name + "\0" + sql)` fingerprint;
/// the Rust migrator recomputes it before trusting the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationDefinition {
    pub version: i32,
    pub name: String,
    pub sql: String,
    pub checksum: String,
}

/// The baseline row recorded when the base DDL is installed (version 0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationBaseline {
    pub version: i32,
    pub name: String,
    pub checksum: String,
}

/// Portable snapshot of the PostgreSQL schema and ordered migration history.
/// `pm-schema-bundle` reads `proofmesh/schema/sql/manifest.json` and generates
/// `pm-data/src/schema_bundle.json`, which the Rust Host embeds at compile time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaMigrationBundle {
    pub format: u32,
    pub base_schema: String,
    pub triggers: String,
    pub migration_table_sql: String,
    pub migration_table_upgrade_sql: String,
    pub baseline: SchemaMigrationBaseline,
    pub migrations: Vec<SchemaMigrationDefinition>,
}

/// Outcome of one `apply_schema_migrations` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationApplyReport {
    /// Versions applied by this run, in ascending order (empty for a no-op).
    pub applied_versions: Vec<i32>,
    /// Versions whose empty checksum was adopted by this run.
    pub adopted_versions: Vec<i32>,
    /// Highest version recorded after the run.
    pub highest_version: i32,
    /// Whether the baseline row already existed when the run started.
    pub baseline_recorded: bool,
}
