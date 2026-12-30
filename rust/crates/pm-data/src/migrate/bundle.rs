use super::{lease_index, MigrationError};
use pm_domain::{
    SchemaMigrationBundle, SCHEMA_MIGRATION_BASELINE_CHECKSUM, SCHEMA_MIGRATION_BASELINE_NAME,
    SCHEMA_MIGRATION_BASELINE_VERSION,
};
use sha2::{Digest, Sha256};

/// Format version understood by this build.
pub const SCHEMA_BUNDLE_FORMAT: u32 = 1;

/// The JSON bundle generated at compile time from `proofmesh/schema/sql/`.
const SCHEMA_BUNDLE_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/schema_bundle.json"));

/// Raw JSON of the schema bundle compiled into this binary.
pub fn embedded_schema_bundle() -> &'static str {
    SCHEMA_BUNDLE_JSON
}

/// Parse and validate the embedded schema bundle.
pub fn load_schema_bundle() -> Result<SchemaMigrationBundle, MigrationError> {
    let bundle: SchemaMigrationBundle = serde_json::from_str(SCHEMA_BUNDLE_JSON)
        .map_err(|error| MigrationError::InvalidBundle(error.to_string()))?;
    validate_schema_bundle(&bundle)?;
    Ok(bundle)
}

/// Python-compatible migration fingerprint: `sha256(name + "\0" + sql)`.
pub fn migration_checksum(name: &str, sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update([0u8]);
    hasher.update(sql.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(super) fn validate_schema_bundle(bundle: &SchemaMigrationBundle) -> Result<(), MigrationError> {
    if bundle.format != SCHEMA_BUNDLE_FORMAT {
        return Err(MigrationError::InvalidBundle(format!(
            "unsupported format {} (expected {SCHEMA_BUNDLE_FORMAT})",
            bundle.format
        )));
    }
    for (field, value) in [
        ("base_schema", bundle.base_schema.as_str()),
        ("triggers", bundle.triggers.as_str()),
        ("migration_table_sql", bundle.migration_table_sql.as_str()),
        (
            "migration_table_upgrade_sql",
            bundle.migration_table_upgrade_sql.as_str(),
        ),
    ] {
        if value.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!("{field} is empty")));
        }
    }
    if bundle.baseline.version != SCHEMA_MIGRATION_BASELINE_VERSION
        || bundle.baseline.name != SCHEMA_MIGRATION_BASELINE_NAME
        || bundle.baseline.checksum != SCHEMA_MIGRATION_BASELINE_CHECKSUM
    {
        return Err(MigrationError::InvalidBundle(format!(
            "baseline must be ({SCHEMA_MIGRATION_BASELINE_VERSION}, \
             {SCHEMA_MIGRATION_BASELINE_NAME:?}, {SCHEMA_MIGRATION_BASELINE_CHECKSUM:?}), got \
             ({}, {:?}, {:?})",
            bundle.baseline.version, bundle.baseline.name, bundle.baseline.checksum
        )));
    }
    let mut previous = bundle.baseline.version;
    for migration in &bundle.migrations {
        if migration.version <= previous {
            return Err(MigrationError::InvalidBundle(format!(
                "migration versions must be strictly increasing after {previous}: got {} ({:?})",
                migration.version, migration.name
            )));
        }
        if migration.name.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} needs a non-empty name",
                migration.version
            )));
        }
        if migration.sql.trim().is_empty() {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} ({:?}) has no SQL",
                migration.version, migration.name
            )));
        }
        let expected = migration_checksum(&migration.name, &migration.sql);
        if migration.checksum != expected {
            return Err(MigrationError::InvalidBundle(format!(
                "migration {} ({:?}) checksum {} does not match its name/sql ({expected})",
                migration.version, migration.name, migration.checksum
            )));
        }
        previous = migration.version;
    }
    lease_index::validate(bundle)
}
