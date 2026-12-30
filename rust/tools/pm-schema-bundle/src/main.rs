//! Export the format-1 embedded schema bundle (default) or the full release
//! `manifest.json` (`--manifest`) from `proofmesh/schema/sql/`.
use std::{
    env,
    error::Error,
    io::{self, Write},
    path::Path,
};

fn main() -> Result<(), Box<dyn Error>> {
    let mut emit_manifest = false;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--manifest" => emit_manifest = true,
            other => {
                return Err(
                    format!("unknown argument '{other}' (expected no args or --manifest)").into(),
                )
            }
        }
    }

    let loaded = pm_schema_bundle::load_from_dir(Path::new("proofmesh/schema/sql"), true)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if emit_manifest {
        serde_json::to_writer_pretty(&mut out, &loaded.manifest)?;
    } else {
        serde_json::to_writer_pretty(&mut out, &loaded.bundle)?;
    }
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
