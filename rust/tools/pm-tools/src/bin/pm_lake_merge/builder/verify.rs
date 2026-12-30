use super::lean::{compile_one_module, probe_lean_version};
use super::{DagSpec, ResolvedLeanPath, VerifyOptions, VerifyOutcome};
use crate::cache::{compute_env_fingerprint, is_verifiable_baseline_sha256, OleanCache};
use crate::file_lock::ExclusiveLock;
use crate::mem_gate::SystemMemoryProbe;
use crate::scheduler::{run_dag_scheduler, SchedulerInput};
use pm_domain::MultiMergeReceiptPayload;
use pm_service::verifier::assembly::multi_file::{
    sha256_hex, MultiFileManifestSummary, TASK_PACKAGE_NAME,
};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const LEAN_COMPILE_FLAGS: &[&str] = &["-DautoImplicit=false"];

fn verify_manifest_files_on_disk(
    project_dir: &Path,
    manifest: &MultiFileManifestSummary,
) -> Result<(), String> {
    for entry in &manifest.files {
        let bytes = fs::read(project_dir.join(&entry.rel_path))
            .map_err(|e| format!("read {}: {e}", entry.rel_path))?;
        if bytes.len() as u64 != entry.bytes || sha256_hex(&bytes) != entry.sha256 {
            return Err(format!(
                "manifest hash mismatch on disk for {}",
                entry.rel_path
            ));
        }
    }
    Ok(())
}

/// Always acquire before any cache lock, including for uncached writers.
/// Lock the directory inode itself on Unix so aliases contend and a writable
/// sandbox cannot unlink a lock file.
fn lock_build_dir(dir: &Path) -> Result<ExclusiveLock, String> {
    #[cfg(unix)]
    {
        let file =
            File::open(dir).map_err(|e| format!("open --build-dir {}: {e}", dir.display()))?;
        ExclusiveLock::try_acquire(file).map_err(|err| {
            if err.kind() == std::io::ErrorKind::WouldBlock {
                format!(
                    "--build-dir {} is already in use; retry or choose another directory",
                    dir.display()
                )
            } else {
                format!("lock --build-dir {}: {err}", dir.display())
            }
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join(".pm-lake-merge.lock"))
            .map_err(|e| format!("cannot exclusively lock --build-dir {}: {e}", dir.display()))
    }
}

/// Verifies every file on disk matches `manifest.json`, compiles the full
/// module DAG in parallel topological order with `-DautoImplicit=false` inside
/// the configured sandbox (with `build_dir` strictly outside `project_dir` so
/// `project_dir` stays read-only), and parses the kernel audit verdict from
/// `ProofMeshTask/Audit.lean`.
pub fn verify_exported_project(
    project_dir: &Path,
    build_dir: &Path,
    opts: &VerifyOptions,
    baseline: &ResolvedLeanPath,
) -> Result<VerifyOutcome, String> {
    let started = Instant::now();
    let project_canon = fs::canonicalize(project_dir)
        .map_err(|e| format!("canonicalize project_dir {}: {e}", project_dir.display()))?;
    fs::create_dir_all(build_dir)
        .map_err(|e| format!("create build dir {}: {e}", build_dir.display()))?;
    let build_canon = fs::canonicalize(build_dir)
        .map_err(|e| format!("canonicalize build_dir {}: {e}", build_dir.display()))?;
    if build_canon.starts_with(&project_canon) || project_canon.starts_with(&build_canon) {
        return Err(
            "build_dir must be separate from project_dir so project sources remain strictly read-only"
                .into(),
        );
    }
    let _build_lock = lock_build_dir(&build_canon)?;
    fs::create_dir_all(build_canon.join(TASK_PACKAGE_NAME))
        .map_err(|e| format!("create package dir in {}: {e}", build_canon.display()))?;
    let effective_lean_path = baseline.joined(Some(&build_canon))?;
    let fingerprint = || {
        let version = probe_lean_version(
            &opts.sandbox,
            &opts.lean_bin,
            &effective_lean_path,
            &project_canon,
            &build_canon,
        )?;
        compute_env_fingerprint(&opts.lean_bin, &version, &baseline.dirs)
    };

    let (olean_cache, env_fingerprint_sha256) = match opts
        .cache
        .as_ref()
        .filter(|_| baseline.cacheable)
    {
        Some(cfg) => {
            if !is_verifiable_baseline_sha256(&opts.baseline_manifest_sha256) {
                eprintln!(
                    "[pm-lake-merge] warning: disabling persistent .olean cache because baseline_manifest_sha256 is unset or all-zero; falling back to cold build"
                );
                (None, String::new())
            } else {
                let opened = OleanCache::open_checked(cfg.clone(), &project_canon, &build_canon)?;
                match fingerprint() {
                    Ok(fp) => (Some(Arc::new(opened)), fp),
                    Err(reason) => {
                        eprintln!(
                            "[pm-lake-merge] warning: disabling persistent .olean cache because compilation environment could not be verified ({reason}); falling back to cold build"
                        );
                        (None, String::new())
                    }
                }
            }
        }
        None => (None, String::new()),
    };

    let manifest: MultiFileManifestSummary = serde_json::from_slice(
        &fs::read(project_canon.join("manifest.json"))
            .map_err(|e| format!("read manifest.json: {e}"))?,
    )
    .map_err(|e| format!("parse manifest.json: {e}"))?;
    let dag: DagSpec = serde_json::from_slice(
        &fs::read(project_canon.join("dag.json")).map_err(|e| format!("read dag.json: {e}"))?,
    )
    .map_err(|e| format!("parse dag.json: {e}"))?;

    // Integrity check before compilation.
    verify_manifest_files_on_disk(&project_canon, &manifest)?;
    // Re-verify canonical manifest_sha256 over manifest.json contents.
    let canonical = serde_json::json!({
        "allowed_imports": &manifest.allowed_imports,
        "files": &manifest.files,
        "format_version": manifest.format_version,
        "frozen_statement_sha256": &manifest.frozen_statement_sha256,
        "merge_version": manifest.merge_version,
        "module_name": &manifest.module_name,
        "node_count": manifest.node_count,
        "target": &manifest.target,
        "task_id": &manifest.task_id,
        "total_source_bytes": manifest.total_source_bytes,
    });
    let recomputed = sha256_hex(
        serde_json::to_string(&canonical)
            .map_err(|e| e.to_string())?
            .as_bytes(),
    );
    if recomputed != manifest.manifest_sha256 {
        return Err(format!(
            "manifest.json self-hash mismatch: expected {}, got {recomputed}",
            manifest.manifest_sha256
        ));
    }

    let src_hashes: BTreeMap<String, String> = manifest
        .files
        .iter()
        .map(|f| (f.rel_path.clone(), f.sha256.clone()))
        .collect();
    let total = dag.modules.len();

    let target_name = manifest.target.clone();
    let project_dir_for_compile = project_canon.clone();
    let build_dir_for_compile = build_canon.clone();
    let path_for_compile = effective_lean_path.clone();
    let mut sandbox = opts.sandbox.clone();
    if let Some(ref cache) = olean_cache {
        let cache_mask =
            fs::canonicalize(cache.root()).unwrap_or_else(|_| cache.root().to_path_buf());
        sandbox.masked_secret_paths.push(cache_mask);
    }
    let lean_bin = opts.lean_bin.clone();
    let lean_threads = opts.lean_threads;
    let memory_mb = opts.memory_mb;
    let timeout_secs = opts.module_timeout_secs;

    let sched = run_dag_scheduler(
        SchedulerInput {
            task_id: manifest.task_id.clone(),
            modules: dag.modules,
            src_hashes,
            build_dir: build_canon.clone(),
            toolchain: opts.toolchain.clone(),
            baseline_manifest_sha256: opts.baseline_manifest_sha256.clone(),
            env_fingerprint_sha256: env_fingerprint_sha256.clone(),
            lean_args: LEAN_COMPILE_FLAGS.iter().map(|s| (*s).to_owned()).collect(),
            jobs: opts.jobs,
            memory_mb: opts.memory_mb,
            min_free_memory_mb: opts.min_free_memory_mb,
            olean_cache: olean_cache.clone(),
        },
        SystemMemoryProbe,
        || {
            verify_manifest_files_on_disk(&project_canon, &manifest)?;
            if olean_cache.is_some() && fingerprint()? != env_fingerprint_sha256 {
                return Err("Lean compilation environment changed during build; refusing cache publication and verification, retry with a stable baseline".into());
            }
            Ok(())
        },
        move |m| {
            compile_one_module(
                &sandbox,
                &lean_bin,
                &path_for_compile,
                &project_dir_for_compile,
                &build_dir_for_compile,
                m,
                &target_name,
                lean_threads,
                memory_mb,
                timeout_secs,
            )
        },
    )?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (outcome, failure_class, axioms, detail) =
        if let Some((out, fc, det)) = sched.failure.clone() {
            (out, Some(fc), Vec::new(), Some(det))
        } else if sched.completed != total {
            (
                "infra_fault".to_owned(),
                Some("environment".to_owned()),
                Vec::new(),
                Some(format!(
                    "DAG scheduler exited with {}/{total} modules compiled",
                    sched.completed
                )),
            )
        } else if let Some(ax) = sched.audit_axioms.clone() {
            ("passed".to_owned(), None, ax, None)
        } else {
            (
                "failed".to_owned(),
                Some("proof_rejected".to_owned()),
                Vec::new(),
                Some("missing PM_MULTI_MERGE_AUDIT_OK verdict from Audit.lean".to_owned()),
            )
        };

    let payload = MultiMergeReceiptPayload {
        schema_version: 1,
        task_id: manifest.task_id,
        merge_version: manifest.merge_version,
        module_name: manifest.module_name,
        frozen_statement_sha256: manifest.frozen_statement_sha256,
        manifest_sha256: manifest.manifest_sha256,
        node_count: manifest.node_count,
        total_source_bytes: manifest.total_source_bytes,
        outcome,
        failure_class,
        axioms,
        toolchain: opts.toolchain.clone(),
        baseline_manifest_sha256: opts.baseline_manifest_sha256.clone(),
        worker_id: opts.worker_id.clone(),
        elapsed_ms,
        detail,
        artifact_uri: opts.artifact_uri.clone(),
    };

    Ok(VerifyOutcome {
        receipt_payload: payload,
        modules_compiled: sched.completed,
        modules_cached: sched.cached,
        modules_total: total,
    })
}
