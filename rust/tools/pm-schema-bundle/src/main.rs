//! Rebuild the format-1 bundle from the ordered SQL manifest. No database is needed.
use pm_domain::{SchemaMigrationBaseline, SchemaMigrationBundle, SchemaMigrationDefinition};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    base_schema: Vec<PathBuf>,
    triggers: PathBuf,
    migration_table_sql: PathBuf,
    migration_table_upgrade_sql: PathBuf,
    baseline: SchemaMigrationBaseline,
    migrations: Vec<MigrationSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MigrationSource {
    version: i32,
    name: String,
    sql: PathBuf,
    checksum: String,
}

fn generate(root: &Path) -> Result<SchemaMigrationBundle, Box<dyn Error>> {
    let manifest: Manifest = serde_json::from_slice(&fs::read(root.join("manifest.json"))?)?;
    if manifest.format != 1 {
        return Err(format!("unsupported SQL manifest format {}", manifest.format).into());
    }
    let read_sql = |file: &Path| -> io::Result<String> {
        let path = root.join(file);
        fs::read_to_string(&path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
    };
    let mut base_schema = String::new();
    for file in &manifest.base_schema {
        base_schema.push_str(&read_sql(file)?);
    }
    let mut previous = manifest.baseline.version;
    let mut migrations = Vec::with_capacity(manifest.migrations.len());
    for migration in manifest.migrations {
        if migration.version <= previous {
            return Err(format!("migration {} follows {previous}", migration.version).into());
        }
        previous = migration.version;
        let sql = read_sql(&migration.sql)?;
        let mut digest = Sha256::new();
        digest.update(migration.name.as_bytes());
        digest.update([0]);
        digest.update(sql.as_bytes());
        let checksum = format!("{:x}", digest.finalize());
        if checksum != migration.checksum {
            return Err(format!(
                "migration {} ({}) checksum mismatch: expected {}, got {checksum}",
                migration.version, migration.name, migration.checksum
            )
            .into());
        }
        migrations.push(SchemaMigrationDefinition {
            version: migration.version,
            name: migration.name,
            sql,
            checksum,
        });
    }
    Ok(SchemaMigrationBundle {
        format: manifest.format,
        base_schema,
        triggers: read_sql(&manifest.triggers)?,
        migration_table_sql: read_sql(&manifest.migration_table_sql)?,
        migration_table_upgrade_sql: read_sql(&manifest.migration_table_upgrade_sql)?,
        baseline: manifest.baseline,
        migrations,
    })
}

fn main() -> Result<(), Box<dyn Error>> {
    let bundle = generate(Path::new("proofmesh/schema/sql"))?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer_pretty(&mut out, &bundle)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
