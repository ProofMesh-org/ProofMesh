use pm_tools::closeout_retrieval::batch::{retrieve, Index};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{env, fs, process::Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [batch, rest @ ..] = args.as_slice() else {
        return Err(
            "usage: closeout-retrieval BATCH [--index FILE] [--save-index FILE] [--code-sha SHA]"
                .into(),
        );
    };
    let mut input = None;
    let mut save = None;
    let mut code_sha = None;
    for pair in rest.chunks(2) {
        let [flag, val] = pair else {
            return Err("missing option value".into());
        };
        match flag.as_str() {
            "--index" => input = Some(fs::read(val)?),
            "--save-index" => save = Some(val),
            "--code-sha" => code_sha = Some(val.clone()),
            _ => return Err("unknown option".into()),
        }
    }
    let resolved_code_sha = match code_sha {
        Some(sha) => {
            if sha.len() != 40
                || !sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err("--code-sha must be 40 lowercase hex characters".into());
            }
            sha
        }
        None => {
            let git = Command::new("git").args(["rev-parse", "HEAD"]).output()?;
            if !git.status.success() {
                return Err("git HEAD unavailable; pass --code-sha".into());
            }
            String::from_utf8(git.stdout)?.trim().to_owned()
        }
    };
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
        fs::create_dir_all(parent)?;
        let file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(file.as_file(), &v)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
    }
    report["output_sha256"] = json!(hex::encode(Sha256::digest(serde_json::to_vec(&report)?)));
    report["input_sha256"] = json!(hex::encode(hash.finalize()));
    report["code_sha"] = json!(resolved_code_sha);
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
