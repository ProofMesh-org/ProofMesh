use pm_tools::closeout_retrieval::batch::{retrieve, Index};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{env, fs, process::Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [batch, rest @ ..] = args.as_slice() else {
        return Err("usage: closeout-retrieval BATCH [--index FILE] [--save-index FILE]".into());
    };
    let mut input = None;
    let mut save = None;
    for pair in rest.chunks(2) {
        let [flag, path] = pair else {
            return Err("missing path".into());
        };
        match flag.as_str() {
            "--index" => input = Some(fs::read(path)?),
            "--save-index" => save = Some(path),
            _ => return Err("unknown option".into()),
        }
    }
    let bytes = fs::read(batch)?;
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(&bytes));
    if let Some(b) = &input {
        hash.update(Sha256::digest(b));
    }
    let idx = input
        .as_deref()
        .map(Index::load)
        .unwrap_or_else(|| Ok(Index::default()));
    let (mut report, index) = retrieve(idx, serde_json::from_slice(&bytes)?)?;
    if let (Some(path), Some(v)) = (save, index) {
        let parent = std::path::Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(file.as_file(), &v)?;
        file.persist(path)?;
    }
    report["output_sha256"] = json!(hex::encode(Sha256::digest(serde_json::to_vec(&report)?)));
    report["input_sha256"] = json!(hex::encode(hash.finalize()));
    let git = Command::new("git").args(["rev-parse", "HEAD"]).output()?;
    if !git.status.success() {
        return Err("git HEAD unavailable".into());
    }
    report["code_sha"] = json!(String::from_utf8(git.stdout)?.trim());
    let flags = args
        .iter()
        .map(|s| format!("'{}'", s.replace('\'', "'\"'\"'")))
        .collect::<Vec<_>>()
        .join(" ");
    report["repro_command"] = json!(format!(
        "cargo run --manifest-path rust/Cargo.toml -p pm-tools --bin closeout-retrieval -- {flags}"
    ));
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
