//! Build the format-1 embedded schema bundle and release manifest directly from
//! `proofmesh/schema/sql/manifest.json` plus auto-discovered `migrations/*.sql`.

mod frozen;
mod loader;
#[cfg(test)]
mod tests;

pub use loader::load_from_dir;
use pm_domain::{SchemaMigrationBaseline, SchemaMigrationBundle};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestHeader {
    pub format: u32,
    pub base_schema: Vec<PathBuf>,
    pub triggers: PathBuf,
    pub migration_table_sql: PathBuf,
    pub migration_table_upgrade_sql: PathBuf,
    pub baseline: SchemaMigrationBaseline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishedManifest {
    pub format: u32,
    pub base_schema: Vec<String>,
    pub triggers: String,
    pub migration_table_sql: String,
    pub migration_table_upgrade_sql: String,
    pub baseline: SchemaMigrationBaseline,
    pub migrations: Vec<PublishedMigrationEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishedMigrationEntry {
    pub version: i32,
    pub name: String,
    pub sql: String,
    pub checksum: String,
}

pub struct LoadedSchemaSources {
    pub bundle: SchemaMigrationBundle,
    pub manifest: PublishedManifest,
    pub watched_paths: Vec<PathBuf>,
}
