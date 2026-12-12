use std::{env, process::ExitCode};
#[cfg(target_os = "linux")]
mod node_cli;
const USAGE:&str="Usage: pm-worker --version\n       pm-worker (--personal | --shared-drafts) [--once] [--url URL] [--worker-id ID] [--token-file PATH] [--backend lean] [--tier basic] (Linux only)\n       pm-worker --bundle-info\n       pm-worker --probe-host --url URL --worker-id ID\nProbe requires a literal loopback Host and PROOFMESH_TOKEN; a returned job is left to expire.";
fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    #[cfg(target_os = "linux")]
    if matches!(
        env::args().nth(1).as_deref(),
        Some("--personal" | "--shared-drafts")
    ) {
        let shared = args.next().as_deref() == Some("--shared-drafts");
        let Some(options) = node_cli::Options::parse(args) else {
            return usage();
        };
        return match node_cli::run(options, shared) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let mut probe = false;
    let mut url = None;
    let mut worker = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            #[cfg(target_os = "linux")]
            "--bundle-info"
                if !probe && url.is_none() && worker.is_none() && args.next().is_none() =>
            {
                return match node_cli::bundle() {
                    Ok(doc) => {
                        println!("{doc}");
                        ExitCode::SUCCESS
                    }
                    Err(_) => ExitCode::FAILURE,
                };
            }
            "--version" => {
                println!("{}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--probe-host" => probe = true,
            "--url" | "--worker-id" => {
                let Some(v) = args.next().filter(|s| !s.starts_with('-')) else {
                    return usage();
                };
                if arg == "--url" {
                    url = Some(v);
                } else {
                    worker = Some(v);
                }
            }
            _ => return usage(),
        }
    }
    let (true, Some(url), Some(worker), Ok(token)) =
        (probe, url, worker, env::var("PROOFMESH_TOKEN"))
    else {
        return usage();
    };
    match pm_worker::transport::probe_loopback(&url, &worker, &token) {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            if report["ok"] == true {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(_) => usage(),
    }
}
fn usage() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
