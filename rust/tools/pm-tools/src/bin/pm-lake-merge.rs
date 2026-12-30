//! `pm-lake-merge` — multi-file Lean 4 Lake exporter and parallel DAG verifier.
//!
//! Security & privilege separation:
//! - `verify` is strictly credential-free (never reads auth tokens or HMAC keys)
//!   and emits an unsigned `VerifyOutcome` JSON (`--outcome-out`).
//! - `sign` and `settle` handle credentials without ever invoking `lean`.
//! - `run-once` / `daemon` read credentials once (preferring `--token-file` and
//!   `--receipt-key-file`), immediately scrub `PM_MULTI_MERGE_*` from the
//!   process environment before spawning any worker/child, enforce fail-closed
//!   `bwrap` isolation on Linux (`--unshare-user --unshare-net --unshare-pid
//!   --clearenv --cap-drop ALL`, read-only project dir, masked secret files),
//!   and isolate per-task errors with backoff so one bad task never blocks the
//!   queue.

#[cfg(all(test, unix))]
#[path = "pm_lake_merge/build_tests.rs"]
mod build_tests;
#[path = "pm_lake_merge/builder/mod.rs"]
mod builder;
#[path = "pm_lake_merge/cache.rs"]
mod cache;
#[cfg(test)]
#[path = "pm_lake_merge/dag_tests.rs"]
mod dag_tests;
#[path = "pm_lake_merge/diagnostics.rs"]
mod diagnostics;
#[path = "pm_lake_merge/file_lock.rs"]
mod file_lock;
#[path = "pm_lake_merge/http.rs"]
mod http;
#[path = "pm_lake_merge/mem_gate.rs"]
mod mem_gate;
#[path = "pm_lake_merge/runner/mod.rs"]
mod runner;
#[path = "pm_lake_merge/sandbox.rs"]
mod sandbox;
#[path = "pm_lake_merge/scheduler.rs"]
mod scheduler;

use builder::{
    export_ndjson_to_project, resolve_lean_path_from_lake, sign_outcome, verify_exported_project,
    ExportOptions, VerifyOptions, VerifyOutcome, DEFAULT_TOOLCHAIN,
};
use cache::{is_verifiable_baseline_sha256, CacheConfig, DEFAULT_CACHE_MAX_MB};
use http::HostClient;
use mem_gate::DEFAULT_MIN_FREE_MEMORY_MB;
use pm_domain::{MultiMergeReceiptPayload, SignedMultiMergeReceipt};
use runner::{run_cycle, BackoffTracker, CycleConfig, MultiMergeHostApi, RealProjectVerifier};
use sandbox::{
    parse_sandbox_config, probe_sandbox, scrub_secret_env_vars, SandboxMode, ENV_AUTH_TOKEN,
    ENV_RECEIPT_KEY,
};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn usage() -> &'static str {
    "Usage:\n\
     \tpm-lake-merge export (--input <ndjson> | --host-url <url> --task-id <id> [--merge-version <n>] [--token-file <path>]) --out-dir <dir> [--toolchain <tc>] [--mathlib-rev <rev>]\n\
     \tpm-lake-merge verify --project-dir <dir> [--build-dir <dir>] [--cache-dir <dir|none>] [--cache-max-mb <mb>] --lean-bin <path> (--lean-path <path> | --lake-bin <path> --lake-dir <dir>) [--sandbox bwrap|direct-unsafe] [--bwrap-bin <path>] [--jobs <n>] [--lean-threads <n>] [--memory-mb <mb>] [--min-free-memory-mb <mb>] [--module-timeout-secs <s>] [--worker-id <id>] [--toolchain <tc>] [--baseline-manifest-sha256 <hex>] [--outcome-out <path>]\n\
     \tpm-lake-merge sign --outcome <path> --out <path> [--receipt-key-file <path>]\n\
     \tpm-lake-merge settle --host-url <url> --receipt <path> [--token-file <path>]\n\
     \tpm-lake-merge run-once --host-url <url> --work-dir <dir> [--cache-dir <dir|none>] [--cache-max-mb <mb>] --lean-bin <path> (--lean-path <path> | --lake-bin <path> --lake-dir <dir>) [--sandbox bwrap|direct-unsafe] [--bwrap-bin <path>] [--token-file <path>] [--receipt-key-file <path>] [--archive-dir <dir>] [--jobs <n>] [--lean-threads <n>] [--memory-mb <mb>] [--min-free-memory-mb <mb>] [--module-timeout-secs <s>] [--worker-id <id>] [--toolchain <tc>] [--baseline-manifest-sha256 <hex>] [--mathlib-rev <rev>]\n\
     \tpm-lake-merge daemon   (same flags as run-once plus [--poll-secs <n>])\n\
     \nEnvironment (fallback when --token-file / --receipt-key-file are omitted; scrubbed before spawning children):\n\
     \tPM_MULTI_MERGE_TOKEN         Bearer token for /internal/multi-merge/* (export, settle, run-once, daemon)\n\
     \tPM_MULTI_MERGE_RECEIPT_KEY   HMAC-SHA256 signing key for multi-file merge receipts (sign, run-once, daemon)\n"
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let key = &args[i];
        if !key.starts_with("--") {
            return Err(format!("unexpected positional argument {key:?}"));
        }
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {key}"))?;
        map.insert(key.clone(), val.clone());
        i += 2;
    }
    Ok(map)
}

fn req_flag<'a>(flags: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str, String> {
    flags
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required flag {key}"))
}

fn opt_usize(flags: &BTreeMap<String, String>, key: &str, default: usize) -> Result<usize, String> {
    match flags.get(key) {
        None => Ok(default),
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| format!("invalid integer for {key}: {raw:?}")),
    }
}

fn opt_u64(flags: &BTreeMap<String, String>, key: &str, default: u64) -> Result<u64, String> {
    match flags.get(key) {
        None => Ok(default),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid integer for {key}: {raw:?}")),
    }
}

fn read_secret(
    flags: &BTreeMap<String, String>,
    file_flag: &str,
    env_name: &str,
) -> Result<(String, Option<PathBuf>), String> {
    if let Some(path) = flags.get(file_flag) {
        let p = PathBuf::from(path);
        let raw =
            fs::read_to_string(&p).map_err(|e| format!("read {file_flag} {}: {e}", p.display()))?;
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            return Err(format!("{file_flag} {} is empty", p.display()));
        }
        return Ok((trimmed, Some(p)));
    }
    let val =
        env::var(env_name).map_err(|_| format!("{env_name} env var or {file_flag} is required"))?;
    let trimmed = val.trim().to_owned();
    if trimmed.is_empty() {
        return Err(format!("{env_name} is empty"));
    }
    Ok((trimmed, None))
}

fn build_verify_opts(
    flags: &BTreeMap<String, String>,
    masked_secret_paths: Vec<PathBuf>,
    default_cache_dir: Option<PathBuf>,
) -> Result<VerifyOptions, String> {
    let lean_bin = PathBuf::from(req_flag(flags, "--lean-bin")?);
    let base_lean_path = if let Some(lp) = flags.get("--lean-path") {
        lp.clone()
    } else if let (Some(lake_bin), Some(lake_dir)) =
        (flags.get("--lake-bin"), flags.get("--lake-dir"))
    {
        resolve_lean_path_from_lake(&PathBuf::from(lake_bin), &PathBuf::from(lake_dir))?
    } else {
        return Err("provide either --lean-path or both --lake-bin and --lake-dir".into());
    };
    let jobs = opt_usize(flags, "--jobs", 4)?;
    let lean_threads = u16::try_from(opt_usize(flags, "--lean-threads", 2)?)
        .map_err(|_| "invalid --lean-threads".to_owned())?;
    let memory_mb = u32::try_from(opt_usize(flags, "--memory-mb", 12288)?)
        .map_err(|_| "invalid --memory-mb".to_owned())?;
    let min_free_memory_mb = opt_u64(flags, "--min-free-memory-mb", DEFAULT_MIN_FREE_MEMORY_MB)?;
    let module_timeout_secs = opt_u64(flags, "--module-timeout-secs", 300)?;
    let worker_id = flags
        .get("--worker-id")
        .cloned()
        .unwrap_or_else(|| "local-lake-merge".to_owned());
    let toolchain = flags
        .get("--toolchain")
        .cloned()
        .unwrap_or_else(|| DEFAULT_TOOLCHAIN.to_owned());
    let baseline_manifest_sha256 = flags
        .get("--baseline-manifest-sha256")
        .cloned()
        .unwrap_or_else(|| "0".repeat(64));
    let artifact_uri = flags.get("--artifact-uri").cloned();
    let sandbox = parse_sandbox_config(
        flags.get("--sandbox").map(String::as_str),
        flags.get("--bwrap-bin").map(String::as_str),
        masked_secret_paths,
    )?;
    let cache_max_mb = opt_u64(flags, "--cache-max-mb", DEFAULT_CACHE_MAX_MB)?;
    let baseline_verified = is_verifiable_baseline_sha256(&baseline_manifest_sha256);
    let cache_dir = match flags.get("--cache-dir").map(|s| s.trim()) {
        Some("") | Some("none") | Some("off") | Some("disabled") => None,
        Some(dir) => {
            if baseline_verified {
                Some(PathBuf::from(dir))
            } else {
                eprintln!(
                    "[pm-lake-merge] warning: disabling persistent .olean cache (--cache-dir {dir:?}) because --baseline-manifest-sha256 is unset or all-zero; pass a verifiable non-zero 64-hex manifest SHA-256 to enable cross-run caching"
                );
                None
            }
        }
        None => {
            if default_cache_dir.is_some() && !baseline_verified {
                eprintln!(
                    "[pm-lake-merge] persistent .olean cache disabled by default (no verifiable --baseline-manifest-sha256); running cold builds"
                );
                None
            } else {
                default_cache_dir
            }
        }
    };
    let cache = cache_dir.map(|dir| CacheConfig {
        dir,
        max_bytes: cache_max_mb.saturating_mul(1024 * 1024),
    });
    Ok(VerifyOptions {
        lean_bin,
        base_lean_path,
        jobs,
        lean_threads,
        memory_mb,
        module_timeout_secs,
        worker_id,
        toolchain,
        baseline_manifest_sha256,
        artifact_uri,
        sandbox,
        cache,
        min_free_memory_mb,
    })
}

fn cmd_export(flags: &BTreeMap<String, String>) -> Result<(), String> {
    let out_dir = PathBuf::from(req_flag(flags, "--out-dir")?);
    let opts = ExportOptions {
        toolchain: flags
            .get("--toolchain")
            .cloned()
            .unwrap_or_else(|| DEFAULT_TOOLCHAIN.to_owned()),
        mathlib_rev: flags.get("--mathlib-rev").cloned(),
    };

    let (_tmp_guard, ndjson_path) = if let Some(input) = flags.get("--input") {
        (None, PathBuf::from(input))
    } else {
        let host_url = req_flag(flags, "--host-url")?;
        let task_id = req_flag(flags, "--task-id")?;
        let (token, _) = read_secret(flags, "--token-file", ENV_AUTH_TOKEN)?;
        scrub_secret_env_vars();
        let merge_version = match flags.get("--merge-version") {
            None => None,
            Some(raw) => Some(
                raw.parse::<i32>()
                    .map_err(|_| format!("invalid --merge-version: {raw:?}"))?,
            ),
        };
        let tmp = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
        let path = tmp.path().join("export.ndjson");
        let client = HostClient::new(host_url, token)?;
        let bytes = client
            .download_export_ndjson(task_id, merge_version, &path)
            .map_err(|e| e.to_string())?;
        eprintln!("[pm-lake-merge] downloaded {bytes} bytes of NDJSON for {task_id}");
        (Some(tmp), path)
    };

    let manifest = export_ndjson_to_project(&ndjson_path, &out_dir, &opts)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "task_id": manifest.task_id,
            "merge_version": manifest.merge_version,
            "node_count": manifest.node_count,
            "total_source_bytes": manifest.total_source_bytes,
            "manifest_sha256": manifest.manifest_sha256,
            "out_dir": out_dir.display().to_string(),
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}

/// Strictly credential-free compilation & kernel audit. Never reads tokens or
/// HMAC receipt keys; outputs an unsigned `VerifyOutcome` JSON for a separate
/// trusted `pm-lake-merge sign` step.
fn cmd_verify(flags: &BTreeMap<String, String>) -> Result<(), String> {
    if flags.contains_key("--sign-receipt-out") || flags.contains_key("--receipt-key-file") {
        return Err(
            "`verify` is strictly credential-free and cannot sign receipts; pass --outcome-out <path> and run `pm-lake-merge sign` in a separate trusted process"
                .into(),
        );
    }
    scrub_secret_env_vars();
    let project_dir = PathBuf::from(req_flag(flags, "--project-dir")?);
    let opts = build_verify_opts(flags, Vec::new(), None)?;

    let (_tmp_build, build_dir) = if let Some(dir) = flags.get("--build-dir") {
        let p = PathBuf::from(dir);
        fs::create_dir_all(&p).map_err(|e| format!("mkdir {}: {e}", p.display()))?;
        (None, p)
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("pm-lake-build-")
            .tempdir()
            .map_err(|e| format!("create temp build dir: {e}"))?;
        let p = tmp.path().to_path_buf();
        (Some(tmp), p)
    };

    let baseline = opts.resolve_lean_path(&project_dir)?;
    probe_sandbox(
        &opts.sandbox,
        &opts.lean_bin,
        &baseline.joined(None)?,
        &build_dir,
    )?;
    if opts.sandbox.mode == SandboxMode::DirectUnsafe {
        eprintln!(
            "[pm-lake-merge] WARNING: running Lean with --sandbox direct-unsafe (env cleared + no_new_privs; ensure outer container/VM isolation)"
        );
    }

    let outcome = verify_exported_project(&project_dir, &build_dir, &opts, &baseline)?;
    if let Some(out_path) = flags.get("--outcome-out") {
        fs::write(
            out_path,
            serde_json::to_string_pretty(&outcome).map_err(|e| e.to_string())? + "\n",
        )
        .map_err(|e| format!("write {out_path}: {e}"))?;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&outcome).map_err(|e| e.to_string())?
    );
    if outcome.receipt_payload.outcome == "passed" {
        Ok(())
    } else {
        Err(format!(
            "verification finished with outcome={} failure_class={:?}",
            outcome.receipt_payload.outcome, outcome.receipt_payload.failure_class
        ))
    }
}

/// Separate trusted signer process: reads an unsigned `VerifyOutcome` JSON,
/// signs it with `PM_MULTI_MERGE_RECEIPT_KEY` (or `--receipt-key-file`), and
/// never invokes `lean`.
fn cmd_sign(flags: &BTreeMap<String, String>) -> Result<(), String> {
    let outcome_path = PathBuf::from(req_flag(flags, "--outcome")?);
    let out_path = PathBuf::from(req_flag(flags, "--out")?);
    let (receipt_key, _) = read_secret(flags, "--receipt-key-file", ENV_RECEIPT_KEY)?;
    scrub_secret_env_vars();
    let outcome: VerifyOutcome = serde_json::from_slice(
        &fs::read(&outcome_path).map_err(|e| format!("read {}: {e}", outcome_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", outcome_path.display()))?;
    let signed = sign_outcome(&outcome, &receipt_key).map_err(|e| e.to_string())?;
    fs::write(
        &out_path,
        serde_json::to_string_pretty(&signed).map_err(|e| e.to_string())? + "\n",
    )
    .map_err(|e| format!("write {}: {e}", out_path.display()))?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "task_id": outcome.receipt_payload.task_id,
            "merge_version": outcome.receipt_payload.merge_version,
            "outcome": outcome.receipt_payload.outcome,
            "manifest_sha256": outcome.receipt_payload.manifest_sha256,
            "signed_receipt_path": out_path.display().to_string(),
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}

/// Separate trusted settlement process: submits a pre-signed receipt JSON to
/// `pm-host` without ever invoking `lean`.
fn cmd_settle(flags: &BTreeMap<String, String>) -> Result<(), String> {
    let host_url = req_flag(flags, "--host-url")?;
    let receipt_path = PathBuf::from(req_flag(flags, "--receipt")?);
    let (token, _) = read_secret(flags, "--token-file", ENV_AUTH_TOKEN)?;
    scrub_secret_env_vars();
    let signed: SignedMultiMergeReceipt = serde_json::from_slice(
        &fs::read(&receipt_path).map_err(|e| format!("read {}: {e}", receipt_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", receipt_path.display()))?;
    let payload: MultiMergeReceiptPayload =
        serde_json::from_str(&signed.payload).map_err(|e| format!("parse receipt payload: {e}"))?;
    let client = HostClient::new(host_url, token)?;
    let settled = client
        .settle_task(&payload.task_id, &signed)
        .map_err(|e| e.to_string())?;
    println!(
        "{}",
        serde_json::to_string_pretty(&settled).map_err(|e| e.to_string())?
    );
    Ok(())
}

struct CoordinatorRuntime {
    client: HostClient,
    receipt_key: String,
    work_dir: PathBuf,
    archive_dir: Option<PathBuf>,
    verify_opts: VerifyOptions,
    export_opts: ExportOptions,
}

fn init_coordinator(flags: &BTreeMap<String, String>) -> Result<CoordinatorRuntime, String> {
    let host_url = req_flag(flags, "--host-url")?;
    let work_dir = PathBuf::from(req_flag(flags, "--work-dir")?);
    fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir {}: {e}", work_dir.display()))?;

    // Read secrets once and scrub env vars immediately before initializing
    // sandbox/threads so no child can inherit them.
    let (token, token_file) = read_secret(flags, "--token-file", ENV_AUTH_TOKEN)?;
    let (receipt_key, key_file) = read_secret(flags, "--receipt-key-file", ENV_RECEIPT_KEY)?;
    scrub_secret_env_vars();

    let mut masked_secrets = Vec::new();
    if let Some(p) = token_file {
        masked_secrets.push(p);
    }
    if let Some(p) = key_file {
        masked_secrets.push(p);
    }

    let verify_opts = build_verify_opts(flags, masked_secrets, Some(work_dir.join("olean-cache")))?;
    probe_sandbox(
        &verify_opts.sandbox,
        &verify_opts.lean_bin,
        &verify_opts.resolve_lean_path(&work_dir)?.joined(None)?,
        &work_dir,
    )?;
    if verify_opts.sandbox.mode == SandboxMode::DirectUnsafe {
        eprintln!(
            "[pm-lake-merge] WARNING: running coordinator with --sandbox direct-unsafe; prefer --sandbox bwrap or split `verify` + `sign`/`settle` across separate OS users"
        );
    }
    let export_opts = ExportOptions {
        toolchain: verify_opts.toolchain.clone(),
        mathlib_rev: flags.get("--mathlib-rev").cloned(),
    };
    let archive_dir = flags.get("--archive-dir").map(PathBuf::from);
    if let Some(dir) = &archive_dir {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    let client = HostClient::new(host_url, token)?;
    Ok(CoordinatorRuntime {
        client,
        receipt_key,
        work_dir,
        archive_dir,
        verify_opts,
        export_opts,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    if matches!(cmd, "-h" | "--help" | "help") {
        print!("{}", usage());
        return ExitCode::SUCCESS;
    }
    if matches!(cmd, "-V" | "--version") {
        println!("pm-lake-merge {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let flags = match parse_flags(&args[1..]) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: {e}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    let res = match cmd {
        "export" => cmd_export(&flags),
        "verify" => cmd_verify(&flags),
        "sign" => cmd_sign(&flags),
        "settle" => cmd_settle(&flags),
        "run-once" => init_coordinator(&flags).and_then(|rt| {
            let verifier = RealProjectVerifier {
                opts: &rt.verify_opts,
            };
            let cfg = CycleConfig {
                work_dir: &rt.work_dir,
                archive_dir: rt.archive_dir.as_ref(),
                export_opts: &rt.export_opts,
                receipt_key: &rt.receipt_key,
            };
            let mut backoff = BackoffTracker::default();
            run_cycle(&rt.client, &verifier, &cfg, &mut backoff, &Instant::now)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }),
        "daemon" => {
            let poll_secs = match opt_u64(&flags, "--poll-secs", 30) {
                Ok(s) => s.max(5),
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            };
            match init_coordinator(&flags) {
                Ok(rt) => {
                    let verifier = RealProjectVerifier {
                        opts: &rt.verify_opts,
                    };
                    let cfg = CycleConfig {
                        work_dir: &rt.work_dir,
                        archive_dir: rt.archive_dir.as_ref(),
                        export_opts: &rt.export_opts,
                        receipt_key: &rt.receipt_key,
                    };
                    let mut backoff = BackoffTracker::default();
                    loop {
                        if let Err(e) =
                            run_cycle(&rt.client, &verifier, &cfg, &mut backoff, &Instant::now)
                        {
                            eprintln!("[pm-lake-merge] list_pending cycle error: {e}");
                        }
                        std::thread::sleep(Duration::from_secs(poll_secs));
                    }
                }
                Err(e) => Err(e),
            }
        }
        _ => {
            eprintln!("unknown subcommand {cmd:?}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
