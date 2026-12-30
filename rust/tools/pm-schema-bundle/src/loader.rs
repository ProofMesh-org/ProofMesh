use super::frozen::verify_frozen_history;
use super::{LoadedSchemaSources, ManifestHeader, PublishedManifest, PublishedMigrationEntry};
use pm_domain::{SchemaMigrationBundle, SchemaMigrationDefinition};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

fn is_valid_migration_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn parse_migration_filename(file_name: &str) -> Result<(i32, String), String> {
    let Some(stem) = file_name.strip_suffix(".sql") else {
        return Err(format!(
            "unexpected non-SQL file in migrations/: {file_name}"
        ));
    };
    let Some((ver_raw, name)) = stem.split_once('-') else {
        return Err(format!(
            "migration filename must be <version>-<kebab-name>.sql: {file_name}"
        ));
    };
    if ver_raw.is_empty() || !ver_raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "migration version prefix must be ASCII digits: {file_name}"
        ));
    }
    let version: i32 = ver_raw
        .parse()
        .map_err(|e| format!("invalid i32 migration version in {file_name}: {e}"))?;
    if version <= 0 {
        return Err(format!("migration version must be > 0: {file_name}"));
    }
    if !is_valid_migration_name(name) {
        return Err(format!(
            "migration name must be lowercase kebab-case ([a-z0-9-]): {file_name}"
        ));
    }
    Ok((version, name.to_string()))
}

fn compute_checksum(name: &str, sql: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(name.as_bytes());
    digest.update([0]);
    digest.update(sql.as_bytes());
    format!("{:x}", digest.finalize())
}

fn rel_slash(path: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        let s = comp
            .as_os_str()
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 SQL path: {}", path.display()))?;
        parts.push(s);
    }
    Ok(parts.join("/"))
}

/// Load `manifest.json` plus all `migrations/*.sql` under `root`.
/// When `enforce_frozen_history` is true, verifies that published migrations
/// `1..=47` remain present and byte-identical.
pub fn load_from_dir(
    root: &Path,
    enforce_frozen_history: bool,
) -> Result<LoadedSchemaSources, Box<dyn Error>> {
    let manifest_path = root.join("manifest.json");
    let header: ManifestHeader = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    if header.format != 1 {
        return Err(format!("unsupported SQL manifest format {}", header.format).into());
    }

    let mut watched_paths = vec![manifest_path, root.join("migrations")];
    let mut read_sql = |rel: &Path| -> io::Result<String> {
        let full = root.join(rel);
        let text = fs::read_to_string(&full)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", full.display())))?;
        watched_paths.push(full);
        Ok(text)
    };

    let mut base_schema = String::new();
    let mut base_schema_paths = Vec::with_capacity(header.base_schema.len());
    for file in &header.base_schema {
        base_schema.push_str(&read_sql(file)?);
        base_schema_paths.push(rel_slash(file)?);
    }
    let triggers = read_sql(&header.triggers)?;
    let migration_table_sql = read_sql(&header.migration_table_sql)?;
    let migration_table_upgrade_sql = read_sql(&header.migration_table_upgrade_sql)?;

    let migrations_dir = root.join("migrations");
    let mut discovered: BTreeMap<i32, (String, String, PathBuf)> = BTreeMap::new();
    for entry in fs::read_dir(&migrations_dir)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", migrations_dir.display())))?
    {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() {
            return Err(format!(
                "unexpected non-file entry in migrations/: {}",
                path.display()
            )
            .into());
        }
        let file_name = entry
            .file_name()
            .into_string()
            .map_err(|_| format!("non-UTF-8 migration filename: {}", path.display()))?;
        let (version, name) = parse_migration_filename(&file_name)?;
        if let Some((_, existing_file, _)) =
            discovered.insert(version, (name, file_name.clone(), path))
        {
            return Err(format!(
                "duplicate migration version {version}: {existing_file} and {file_name}"
            )
            .into());
        }
    }

    let mut previous = header.baseline.version;
    let mut definitions = Vec::with_capacity(discovered.len());
    let mut published_entries = Vec::with_capacity(discovered.len());
    for (version, (name, file_name, full_path)) in discovered {
        if version <= previous {
            return Err(format!("migration {version} follows {previous}").into());
        }
        previous = version;
        let sql = fs::read_to_string(&full_path)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", full_path.display())))?;
        watched_paths.push(full_path);
        let checksum = compute_checksum(&name, &sql);
        published_entries.push(PublishedMigrationEntry {
            version,
            name: name.clone(),
            sql: format!("migrations/{file_name}"),
            checksum: checksum.clone(),
        });
        definitions.push(SchemaMigrationDefinition {
            version,
            name,
            sql,
            checksum,
        });
    }

    if enforce_frozen_history {
        verify_frozen_history(&definitions)?;
    }

    let manifest = PublishedManifest {
        format: header.format,
        base_schema: base_schema_paths,
        triggers: rel_slash(&header.triggers)?,
        migration_table_sql: rel_slash(&header.migration_table_sql)?,
        migration_table_upgrade_sql: rel_slash(&header.migration_table_upgrade_sql)?,
        baseline: header.baseline.clone(),
        migrations: published_entries,
    };
    let bundle = SchemaMigrationBundle {
        format: header.format,
        base_schema,
        triggers,
        migration_table_sql,
        migration_table_upgrade_sql,
        baseline: header.baseline,
        migrations: definitions,
    };
    Ok(LoadedSchemaSources {
        bundle,
        manifest,
        watched_paths,
    })
}
