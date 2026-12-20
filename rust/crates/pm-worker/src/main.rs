use std::{
    env, fs,
    path::PathBuf,
    process::ExitCode,
    time::{Duration, SystemTime},
};
#[cfg(target_os = "linux")]
mod node_cli;

const DEFAULT_HEARTBEAT_FILE: &str = "/tmp/proofmesh-heartbeat";
const DEFAULT_HEALTHCHECK_MAX_AGE_SECS: u64 = 120;
const USAGE: &str = "Usage: pm-worker --version\n       pm-worker --healthcheck [--max-age SECS]\n       pm-worker (--personal | --shared-drafts) [--once] [--url URL] [--worker-id ID] [--token-file PATH] [--backend lean] [--tier basic] (Linux only)\n       pm-worker --sandbox-external [--only-own | --no-only-own] [--once] [--url URL] [--worker-id ID] [--token-file PATH] [--backend lean] [--tier basic] (Linux only)\n       pm-worker --bundle-info\n       pm-worker --probe-host [--tier basic] [--sandbox-external] --url URL --worker-id ID\nProbe requires an HTTPS or loopback HTTP Host and PROOFMESH_TOKEN; a returned job is left to expire.";

fn healthcheck(mut args: impl Iterator<Item = String>) -> ExitCode {
    let mut max_age = DEFAULT_HEALTHCHECK_MAX_AGE_SECS;
    let mut seen_max_age = false;
    while let Some(arg) = args.next() {
        if arg == "--max-age" && !seen_max_age {
            seen_max_age = true;
            let Some(secs) = args.next().and_then(|v| v.parse::<u64>().ok()) else {
                return usage();
            };
            if secs == 0 {
                return usage();
            }
            max_age = secs;
        } else {
            return usage();
        }
    }
    let path = env::var_os("PROOFMESH_HEARTBEAT_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HEARTBEAT_FILE));
    let Ok(meta) = fs::metadata(&path) else {
        return ExitCode::FAILURE;
    };
    if !meta.is_file() {
        return ExitCode::FAILURE;
    }
    let Ok(modified) = meta.modified() else {
        return ExitCode::FAILURE;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) if age <= Duration::from_secs(max_age) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    let raw: Vec<String> = env::args().skip(1).collect();
    if raw.first().map(String::as_str) == Some("--healthcheck") {
        return healthcheck(raw.into_iter().skip(1));
    }
    let mut args = raw.clone().into_iter();
    #[cfg(target_os = "linux")]
    if matches!(
        raw.first().map(String::as_str),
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
    #[cfg(target_os = "linux")]
    if raw.iter().any(|a| a == "--sandbox-external")
        && !raw
            .iter()
            .any(|a| matches!(a.as_str(), "--probe-host" | "--help" | "-h" | "--version"))
    {
        let Some(options) = node_cli::ContainerOptions::parse(args) else {
            return usage();
        };
        return match node_cli::run_container(options) {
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
    let mut seen_tier = false;
    let mut seen_sandbox = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            #[cfg(target_os = "linux")]
            "--bundle-info"
                if !probe
                    && !seen_tier
                    && !seen_sandbox
                    && url.is_none()
                    && worker.is_none()
                    && args.next().is_none() =>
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
            "--probe-host" if !probe => probe = true,
            "--sandbox-external" if !seen_sandbox => seen_sandbox = true,
            "--tier" if !seen_tier => {
                seen_tier = true;
                if args.next().as_deref() != Some("basic") {
                    return usage();
                }
            }
            "--url" if url.is_none() => {
                let Some(v) = args.next().filter(|s| !s.starts_with('-')) else {
                    return usage();
                };
                url = Some(v);
            }
            "--worker-id" if worker.is_none() => {
                let Some(v) = args.next().filter(|s| !s.starts_with('-')) else {
                    return usage();
                };
                worker = Some(v);
            }
            _ => return usage(),
        }
    }
    let (true, Some(url), Some(worker), Ok(token)) =
        (probe, url, worker, env::var("PROOFMESH_TOKEN"))
    else {
        return usage();
    };
    match pm_worker::transport::probe_host(&url, &worker, &token) {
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
