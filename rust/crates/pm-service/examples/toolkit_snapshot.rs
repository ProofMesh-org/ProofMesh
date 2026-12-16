//! Build and atomically publish a Host-validated toolkit snapshot from committed Git objects only.

use pm_service::mcp::toolkit_ops::{build_snapshot, publish_snapshot};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

fn usage() -> &'static str {
    "Usage: toolkit_snapshot --toolkit-dir <PATH> --revision <40-HEX-SHA> \
     --source-repo <HTTPS-URL> --out <PATH> [--without-literature]"
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut toolkit_dir: Option<PathBuf> = None;
    let mut revision: Option<String> = None;
    let mut source_repo: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut literature = true;

    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--toolkit-dir" => toolkit_dir = args.next().map(PathBuf::from),
            "--revision" => revision = args.next(),
            "--source-repo" => source_repo = args.next(),
            "--out" => out = args.next().map(PathBuf::from),
            "--without-literature" => literature = false,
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

    let (Some(toolkit_dir), Some(revision), Some(source_repo), Some(out)) =
        (toolkit_dir, revision, source_repo, out)
    else {
        eprintln!("missing required arguments\n{}", usage());
        return ExitCode::from(2);
    };

    match build_snapshot(&toolkit_dir, &revision, &source_repo, literature)
        .and_then(|payload| publish_snapshot(&payload, &out).map(|()| payload))
    {
        Ok(payload) => {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            if let Some(entries) = payload.get("entries").and_then(|v| v.as_array()) {
                for entry in entries {
                    if let Some(kind) = entry.get("kind").and_then(|v| v.as_str()) {
                        *counts.entry(kind.to_string()).or_insert(0) += 1;
                    }
                }
            }
            println!("{}", json!({ "revision": revision, "counts": counts }));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}
