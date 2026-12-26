//! `pm-lake-merge` — multi-file Lean 4 Lake exporter and parallel DAG verifier.
//!
//! Supports both standalone offline verification (public reproducibility) and
//! authenticated online settlement against `pm-host`'s `/internal/multi-merge/*`
//! streaming endpoints.

#[path = "pm_lake_merge/builder.rs"]
mod builder;
#[path = "pm_lake_merge/http.rs"]
mod http;

use builder::{
    export_ndjson_to_project, resolve_lean_path_from_lake, sign_outcome, verify_exported_project,
    ExportOptions, VerifyOptions, DEFAULT_TOOLCHAIN,
};
use http::HostClient;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn usage() -> &'static str {
    "Usage:\n\
     \tpm-lake-merge export (--input <ndjson> | --host-url <url> --task-id <id> [--merge-version <n>]) --out-dir <dir> [--toolchain <tc>] [--mathlib-rev <rev>]\n\
     \tpm-lake-merge verify --project-dir <dir> --lean-bin <path> (--lean-path <path> | --lake-bin <path> --lake-dir <dir>) [--jobs <n>] [--lean-threads <n>] [--memory-mb <mb>] [--module-timeout-secs <s>] [--worker-id <id>] [--toolchain <tc>] [--baseline-manifest-sha256 <hex>] [--sign-receipt-out <path>]\n\
     \tpm-lake-merge run-once --host-url <url> --work-dir <dir> --lean-bin <path> (--lean-path <path> | --lake-bin <path> --lake-dir <dir>) [--archive-dir <dir>] [--jobs <n>] [--lean-threads <n>] [--memory-mb <mb>] [--module-timeout-secs <s>] [--worker-id <id>] [--toolchain <tc>] [--baseline-manifest-sha256 <hex>] [--mathlib-rev <rev>]\n\
     \tpm-lake-merge daemon   (same flags as run-once plus [--poll-secs <n>])\n\
     \nEnvironment:\n\
     \tPM_MULTI_MERGE_TOKEN         Bearer token for /internal/multi-merge/*\n\
     \tPM_MULTI_MERGE_RECEIPT_KEY   HMAC-SHA256 signing key for multi-file merge receipts\n"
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

fn build_verify_opts(flags: &BTreeMap<String, String>) -> Result<VerifyOptions, String> {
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
        let token = env::var("PM_MULTI_MERGE_TOKEN")
            .map_err(|_| "PM_MULTI_MERGE_TOKEN env var is required".to_owned())?;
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
        let bytes = client.download_export_ndjson(task_id, merge_version, &path)?;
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

fn cmd_verify(flags: &BTreeMap<String, String>) -> Result<(), String> {
    let project_dir = PathBuf::from(req_flag(flags, "--project-dir")?);
    let opts = build_verify_opts(flags)?;
    let outcome = verify_exported_project(&project_dir, &opts)?;
    if let Some(out_path) = flags.get("--sign-receipt-out") {
        let key = env::var("PM_MULTI_MERGE_RECEIPT_KEY").map_err(|_| {
            "PM_MULTI_MERGE_RECEIPT_KEY env var is required to sign receipt".to_owned()
        })?;
        let signed = sign_outcome(&outcome, &key).map_err(|e| e.to_string())?;
        fs::write(
            out_path,
            serde_json::to_string_pretty(&signed).map_err(|e| e.to_string())? + "\n",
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

fn run_one_cycle(flags: &BTreeMap<String, String>) -> Result<usize, String> {
    let host_url = req_flag(flags, "--host-url")?;
    let work_dir = PathBuf::from(req_flag(flags, "--work-dir")?);
    fs::create_dir_all(&work_dir).map_err(|e| format!("mkdir {}: {e}", work_dir.display()))?;
    let token = env::var("PM_MULTI_MERGE_TOKEN")
        .map_err(|_| "PM_MULTI_MERGE_TOKEN env var is required".to_owned())?;
    let receipt_key = env::var("PM_MULTI_MERGE_RECEIPT_KEY")
        .map_err(|_| "PM_MULTI_MERGE_RECEIPT_KEY env var is required".to_owned())?;
    let verify_opts = build_verify_opts(flags)?;
    let export_opts = ExportOptions {
        toolchain: verify_opts.toolchain.clone(),
        mathlib_rev: flags.get("--mathlib-rev").cloned(),
    };
    let archive_dir = flags.get("--archive-dir").map(PathBuf::from);
    if let Some(dir) = &archive_dir {
        fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }

    let client = HostClient::new(host_url, token)?;
    let pending = client.list_pending_tasks()?;
    eprintln!(
        "[pm-lake-merge] found {} pending multi_file task(s)",
        pending.len()
    );

    for task in &pending {
        let scratch = tempfile::Builder::new()
            .prefix(&format!("mm-{}-v{}-", task.task_id, task.merge_version))
            .tempdir_in(&work_dir)
            .map_err(|e| format!("create scratch dir: {e}"))?;
        let ndjson_path = scratch.path().join("export.ndjson");
        let project_dir = scratch.path().join("project");

        eprintln!(
            "[pm-lake-merge] exporting {} v{} ({} nodes, ~{} bytes)",
            task.task_id, task.merge_version, task.node_count, task.estimated_bytes
        );
        client.download_export_ndjson(&task.task_id, Some(task.merge_version), &ndjson_path)?;
        export_ndjson_to_project(&ndjson_path, &project_dir, &export_opts)?;
        let _ = fs::remove_file(&ndjson_path);

        let outcome = verify_exported_project(&project_dir, &verify_opts)?;
        let signed = sign_outcome(&outcome, &receipt_key).map_err(|e| e.to_string())?;
        let settled = client.settle_task(&task.task_id, &signed)?;
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "task_id": task.task_id,
                "merge_version": task.merge_version,
                "outcome": outcome.receipt_payload.outcome,
                "elapsed_ms": outcome.receipt_payload.elapsed_ms,
                "modules_compiled": outcome.modules_compiled,
                "settled": settled,
            }))
            .map_err(|e| e.to_string())?
        );

        if let (Some(arch), true) = (&archive_dir, outcome.receipt_payload.outcome == "passed") {
            let dest = arch.join(format!("{}-v{}", task.task_id, task.merge_version));
            let _ = fs::remove_dir_all(&dest);
            let _ = fs::remove_dir_all(project_dir.join(".pm-build"));
            let _ = fs::rename(&project_dir, &dest);
        }
    }
    Ok(pending.len())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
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
        "run-once" => run_one_cycle(&flags).map(|_| ()),
        "daemon" => {
            let poll_secs = match opt_u64(&flags, "--poll-secs", 30) {
                Ok(s) => s.max(5),
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(2);
                }
            };
            loop {
                if let Err(e) = run_one_cycle(&flags) {
                    eprintln!("[pm-lake-merge] cycle error: {e}");
                }
                std::thread::sleep(Duration::from_secs(poll_secs));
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
