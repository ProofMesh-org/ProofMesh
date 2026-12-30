//! Compile-time generator for `pm-data`'s embedded `schema_bundle.json`.
//! Eliminates checking a 100+ KiB generated JSON blob into Git while keeping
//! `pm-host` self-contained at runtime.
use std::{env, error::Error, fs, io::Write, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let sql_root = manifest_dir.join("../../../proofmesh/schema/sql");
    let loaded = pm_schema_bundle::load_from_dir(&sql_root, true)?;
    for path in &loaded.watched_paths {
        println!("cargo::rerun-if-changed={}", path.display());
    }

    let out_path = PathBuf::from(env::var("OUT_DIR")?).join("schema_bundle.json");
    let mut file = fs::File::create(out_path)?;
    serde_json::to_writer_pretty(&mut file, &loaded.bundle)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}
