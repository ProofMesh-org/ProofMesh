//! Produce offline route hints and optional Tool-Maker review drafts (never dispatches).

use pm_service::mcp::toolkit_ops::{extraction_draft, route_hints};
use serde_json::{Map, Value};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> &'static str {
    "Usage: toolkit_review [--catalog <PATH> --barrier <ID>] [--merged-proof <PATH> [--threshold <N>]]"
}

fn read_json(path: &PathBuf) -> Result<Value, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    serde_json::from_str(text).map_err(|e| format!("{}: invalid JSON: {e}", path.display()))
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut catalog: Option<PathBuf> = None;
    let mut barrier: Option<String> = None;
    let mut merged_proof: Option<PathBuf> = None;
    let mut threshold: usize = 800;

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--catalog" => catalog = args.next().map(PathBuf::from),
            "--barrier" => barrier = args.next(),
            "--merged-proof" => merged_proof = args.next().map(PathBuf::from),
            "--threshold" => {
                let Some(val) = args.next() else {
                    eprintln!("--threshold requires a nonnegative integer");
                    return ExitCode::from(2);
                };
                match val.parse::<usize>() {
                    Ok(n) => threshold = n,
                    Err(_) => {
                        eprintln!("threshold must be a nonnegative integer");
                        return ExitCode::from(2);
                    }
                }
            }
            "-h" | "--help" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}\n{}", usage());
                return ExitCode::from(2);
            }
        }
    }

    if catalog.is_some() != barrier.is_some() || (catalog.is_none() && merged_proof.is_none()) {
        eprintln!(
            "provide --catalog with --barrier, --merged-proof, or both\n{}",
            usage()
        );
        return ExitCode::from(2);
    }

    let mut report = Map::new();
    if let (Some(cat_path), Some(barrier_id)) = (catalog, barrier) {
        match read_json(&cat_path).and_then(|snap| route_hints(&snap, &barrier_id)) {
            Ok(hints) => {
                report.insert("route".into(), hints);
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    if let Some(proof_path) = merged_proof {
        match read_json(&proof_path).and_then(|proof| extraction_draft(&proof, threshold)) {
            Ok(draft) => {
                report.insert("tool_maker".into(), draft.unwrap_or(Value::Null));
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    match serde_json::to_string_pretty(&Value::Object(report)) {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
