use super::cache::{
    compute_env_fingerprint, is_verifiable_baseline_sha256, CacheConfig, OleanCache,
};
use super::diagnostics::classify_compile_failure;
use super::mem_gate::SystemMemoryProbe;
use super::sandbox::{build_lean_command, SandboxConfig, ENV_AUTH_TOKEN, ENV_RECEIPT_KEY};
use super::scheduler::{run_dag_scheduler, SchedulerInput};
use pm_domain::{
    are_standard_lean_axioms, DomainError, MultiMergeExportFrame, MultiMergeExportHeader,
    MultiMergeReceiptPayload, MultiMergeTopologyNode, SignedMultiMergeReceipt,
};
use pm_service::verifier::assembly::multi_file::{
    node_module_name, node_rel_path, render_audit_module, render_contract_module,
    render_lakefile_toml, render_node_module, render_root_module, render_shared_module, sha256_hex,
    validate_and_order_topology, MultiFileManifestBuilder, MultiFileManifestSummary,
    MultiFileTaskPlan, TASK_PACKAGE_NAME,
};
use pm_service::verifier::multi_merge::sign_multi_merge_receipt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

pub const DEFAULT_TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";
const AUDIT_MARKER: &str = "PM_MULTI_MERGE_AUDIT_OK ";
const LEAN_COMPILE_FLAGS: &[&str] = &["-DautoImplicit=false"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagNodeSpec {
    pub module_name: String,
    pub rel_path: String,
    pub olean_rel_path: String,
    pub deps: Vec<String>,
    pub is_audit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DagSpec {
    pub format_version: u32,
    pub task_id: String,
    pub merge_version: i32,
    pub target: String,
    pub modules: Vec<DagNodeSpec>,
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub toolchain: String,
    pub mathlib_rev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub lean_bin: PathBuf,
    pub base_lean_path: String,
    pub jobs: usize,
    pub lean_threads: u16,
    pub memory_mb: u32,
    pub module_timeout_secs: u64,
    pub worker_id: String,
    pub toolchain: String,
    pub baseline_manifest_sha256: String,
    pub artifact_uri: Option<String>,
    pub sandbox: SandboxConfig,
    pub cache: Option<CacheConfig>,
    pub min_free_memory_mb: u64,
}

/// One ordered search path per build, shared by the sandbox, Lean and cache.
/// A daemon resolves the configured aliases anew for the next task.
pub struct ResolvedLeanPath {
    dirs: Vec<PathBuf>,
    cacheable: bool,
}

impl VerifyOptions {
    pub fn resolve_lean_path(&self, project_dir: &Path) -> Result<ResolvedLeanPath, String> {
        let mut dirs = Vec::new();
        let mut cacheable = true;
        for entry in std::env::split_paths(&self.base_lean_path) {
            if entry.as_os_str().is_empty() {
                continue;
            }
            // Lean runs with project_dir as its working directory.
            let path = project_dir.join(entry);
            match fs::canonicalize(&path) {
                Ok(dir) if dir.is_dir() => dirs.push(dir),
                Ok(_) => {
                    return Err(format!(
                        "LEAN_PATH entry {} is not a directory",
                        path.display()
                    ))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Lake may include unbuilt packages. Preserve cold builds without
                    // passing a path that could appear after fingerprinting.
                    cacheable = false;
                    eprintln!("[pm-lake-merge] warning: ignoring missing LEAN_PATH entry {} and disabling caching", path.display());
                }
                Err(e) => {
                    return Err(format!(
                        "canonicalize LEAN_PATH entry {}: {e}",
                        path.display()
                    ))
                }
            }
        }
        Ok(ResolvedLeanPath { dirs, cacheable })
    }
}

impl ResolvedLeanPath {
    pub fn joined(&self, build_dir: Option<&Path>) -> Result<String, String> {
        std::env::join_paths(
            build_dir
                .into_iter()
                .chain(self.dirs.iter().map(PathBuf::as_path)),
        )
        .map_err(|e| format!("cannot encode resolved LEAN_PATH: {e}"))?
        .into_string()
        .map_err(|_| "resolved LEAN_PATH is not valid UTF-8".into())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub receipt_payload: MultiMergeReceiptPayload,
    pub modules_compiled: usize,
    #[serde(default)]
    pub modules_cached: usize,
    pub modules_total: usize,
}

#[derive(Deserialize)]
struct AuditLine {
    target: String,
    axioms: Vec<String>,
}

/// Two-pass O(1)-RAM export from an NDJSON export file on disk into a
/// standalone multi-file Lean 4 Lake project directory.
pub fn export_ndjson_to_project(
    ndjson_path: &Path,
    out_dir: &Path,
    opts: &ExportOptions,
) -> Result<MultiFileManifestSummary, String> {
    // Pass 1: collect header and lightweight topology (no proof bodies/helpers).
    let (header, topology) = read_ndjson_topology(ndjson_path)?;
    let plan = MultiFileTaskPlan::from_header(&header).map_err(|e| e.to_string())?;
    let validated = validate_and_order_topology(&topology, &header.frozen_statement)
        .map_err(|e| e.to_string())?;

    let pkg_dir = out_dir.join(TASK_PACKAGE_NAME);
    fs::create_dir_all(&pkg_dir).map_err(|e| format!("create {}: {e}", pkg_dir.display()))?;

    let mut manifest_builder = MultiFileManifestBuilder::new(plan.clone());
    let mut dag_modules: Vec<DagNodeSpec> = Vec::with_capacity(topology.len() + 4);

    let shared_mod_name = format!("{TASK_PACKAGE_NAME}.Shared");
    if let Some(shared) = render_shared_module(&plan).map_err(|e| e.to_string())? {
        write_file_checked(out_dir, &shared.rel_path, &shared.content)?;
        manifest_builder.push_auxiliary(&shared);
        dag_modules.push(DagNodeSpec {
            module_name: shared.module_name,
            rel_path: shared.rel_path,
            olean_rel_path: format!("{TASK_PACKAGE_NAME}/Shared.olean"),
            deps: Vec::new(),
            is_audit: false,
        });
    }

    let contract_file = render_contract_module(&plan).map_err(|e| e.to_string())?;
    write_file_checked(out_dir, &contract_file.rel_path, &contract_file.content)?;
    manifest_builder.push_auxiliary(&contract_file);
    let mut contract_deps = Vec::new();
    if plan.has_shared() {
        contract_deps.push(shared_mod_name.clone());
    }
    let contract_mod_name = contract_file.module_name.clone();
    dag_modules.push(DagNodeSpec {
        module_name: contract_file.module_name,
        rel_path: contract_file.rel_path,
        olean_rel_path: format!("{TASK_PACKAGE_NAME}/Contract.olean"),
        deps: contract_deps,
        is_audit: false,
    });

    // Pass 2: stream node frames one by one, writing each module directly to disk.
    let file =
        File::open(ndjson_path).map_err(|e| format!("open {}: {e}", ndjson_path.display()))?;
    let reader = BufReader::with_capacity(256 * 1024, file);
    let mut seen_seqs = BTreeSet::new();
    for (line_no, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| format!("read NDJSON line {}: {e}", line_no + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: MultiMergeExportFrame = serde_json::from_str(trimmed)
            .map_err(|e| format!("parse NDJSON line {}: {e}", line_no + 1))?;
        if let MultiMergeExportFrame::Node(node) = frame {
            if !seen_seqs.insert(node.seq) {
                return Err(format!("duplicate node seq {}", node.seq));
            }
            let rendered = render_node_module(&plan, &node, &validated.seq_by_id)
                .map_err(|e| format!("render node {}: {e}", node.id))?;
            write_file_checked(out_dir, &rendered.rel_path, &rendered.content)?;
            manifest_builder.push_node(&node.id, node.seq, &rendered);

            let mut deps = Vec::new();
            if plan.has_shared() {
                deps.push(shared_mod_name.clone());
            }
            let mut dep_seqs = BTreeSet::new();
            for dep_id in node.deps.iter().chain(&node.children) {
                if let Some(&dep_seq) = validated.seq_by_id.get(dep_id) {
                    if dep_seqs.insert(dep_seq) {
                        deps.push(node_module_name(dep_seq));
                    }
                }
            }
            dag_modules.push(DagNodeSpec {
                module_name: rendered.module_name,
                rel_path: rendered.rel_path,
                olean_rel_path: format!("{TASK_PACKAGE_NAME}/Node_n{}.olean", node.seq),
                deps,
                is_audit: false,
            });
        }
    }
    if seen_seqs.len() != topology.len() {
        return Err(format!(
            "export node count mismatch: pass1={} pass2={}",
            topology.len(),
            seen_seqs.len()
        ));
    }

    let root_file = render_root_module(&plan, validated.root_seq, &validated.root_statement)
        .map_err(|e| e.to_string())?;
    write_file_checked(out_dir, &root_file.rel_path, &root_file.content)?;
    manifest_builder.push_auxiliary(&root_file);
    let mut root_deps = Vec::new();
    if plan.has_shared() {
        root_deps.push(shared_mod_name.clone());
    }
    root_deps.push(contract_mod_name.clone());
    root_deps.push(node_module_name(validated.root_seq));
    dag_modules.push(DagNodeSpec {
        module_name: root_file.module_name.clone(),
        rel_path: root_file.rel_path,
        olean_rel_path: format!("{TASK_PACKAGE_NAME}/Root.olean"),
        deps: root_deps,
        is_audit: false,
    });

    let audit_file = render_audit_module(&plan).map_err(|e| e.to_string())?;
    write_file_checked(out_dir, &audit_file.rel_path, &audit_file.content)?;
    manifest_builder.push_auxiliary(&audit_file);
    let mut audit_deps = Vec::new();
    if plan.has_shared() {
        audit_deps.push(shared_mod_name);
    }
    audit_deps.push(contract_mod_name);
    audit_deps.push(root_file.module_name);
    dag_modules.push(DagNodeSpec {
        module_name: audit_file.module_name,
        rel_path: audit_file.rel_path,
        olean_rel_path: format!("{TASK_PACKAGE_NAME}/Audit.olean"),
        deps: audit_deps,
        is_audit: true,
    });

    let manifest = manifest_builder.finish();
    let dag = DagSpec {
        format_version: manifest.format_version,
        task_id: manifest.task_id.clone(),
        merge_version: manifest.merge_version,
        target: manifest.target.clone(),
        modules: dag_modules,
    };

    write_file_checked(
        out_dir,
        "lean-toolchain",
        &format!("{}\n", opts.toolchain.trim()),
    )?;
    write_file_checked(
        out_dir,
        "lakefile.toml",
        &render_lakefile_toml(&plan, opts.mathlib_rev.as_deref()),
    )?;
    write_file_checked(
        out_dir,
        "manifest.json",
        &(serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())? + "\n"),
    )?;
    write_file_checked(
        out_dir,
        "dag.json",
        &(serde_json::to_string_pretty(&dag).map_err(|e| e.to_string())? + "\n"),
    )?;

    Ok(manifest)
}

fn read_ndjson_topology(
    ndjson_path: &Path,
) -> Result<(MultiMergeExportHeader, Vec<MultiMergeTopologyNode>), String> {
    let file =
        File::open(ndjson_path).map_err(|e| format!("open {}: {e}", ndjson_path.display()))?;
    let reader = BufReader::with_capacity(256 * 1024, file);
    let mut header: Option<MultiMergeExportHeader> = None;
    let mut nodes = Vec::new();
    for (line_no, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| format!("read NDJSON line {}: {e}", line_no + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let frame: MultiMergeExportFrame = serde_json::from_str(trimmed)
            .map_err(|e| format!("parse NDJSON line {}: {e}", line_no + 1))?;
        match frame {
            MultiMergeExportFrame::Header(h) => {
                if header.is_some() {
                    return Err("duplicate header frame in export NDJSON".into());
                }
                header = Some(h);
            }
            MultiMergeExportFrame::Node(n) => {
                nodes.push(MultiMergeTopologyNode {
                    id: n.id,
                    seq: n.seq,
                    root: n.root,
                    statement: n.statement,
                    imports: n.imports,
                    deps: n.deps,
                    children: n.children,
                    decomposed: n.decomposed,
                    has_body: n.body.is_some(),
                });
            }
        }
    }
    let header = header.ok_or_else(|| "missing header frame in export NDJSON".to_owned())?;
    Ok((header, nodes))
}

fn write_file_checked(root: &Path, rel: &str, content: &str) -> Result<(), String> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let mut f = File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(content.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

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
/// sandbox cannot unlink a lock file. Closing the handle releases the lock.
fn lock_build_dir(dir: &Path) -> Result<File, String> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let file =
            File::open(dir).map_err(|e| format!("open --build-dir {}: {e}", dir.display()))?;
        // SAFETY: file owns this descriptor until the build guard is dropped.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Err(format!(
                    "--build-dir {} is already in use; retry or choose another directory",
                    dir.display()
                ));
            }
            return Err(format!("lock --build-dir {}: {err}", dir.display()));
        }
        Ok(file)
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

#[path = "pipes.rs"]
mod pipes;

fn probe_lean_version(
    sandbox: &SandboxConfig,
    lean_bin: &Path,
    lean_path: &str,
    project_dir: &Path,
    build_dir: &Path,
) -> Result<String, String> {
    let mut cmd = build_lean_command(
        sandbox,
        lean_bin,
        &[OsString::from("--version")],
        project_dir,
        build_dir,
        lean_path,
    );
    match pipes::run(&mut cmd, Duration::from_secs(30)) {
        Ok(Some((status, stdout, stderr))) => {
            if !status.success() {
                return Err(format!(
                    "lean --version failed ({status}): {}",
                    stderr.trim()
                ));
            }
            let trimmed = stdout.trim().to_owned();
            if trimmed.is_empty() {
                return Err("lean --version produced empty output".into());
            }
            Ok(trimmed)
        }
        Ok(None) => Err("lean --version timed out after 30s".into()),
        Err(e) => Err(format!("spawn lean --version: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_one_module(
    sandbox: &SandboxConfig,
    lean_bin: &Path,
    lean_path: &str,
    project_dir: &Path,
    build_dir: &Path,
    module: &DagNodeSpec,
    expected_target: &str,
    lean_threads: u16,
    memory_mb: u32,
    timeout_secs: u64,
) -> Result<Option<Vec<String>>, (String, String, String)> {
    let src_path = project_dir.join(&module.rel_path);
    let olean_path = build_dir.join(&module.olean_rel_path);
    if let Some(parent) = olean_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let lean_args: Vec<OsString> = vec![
        OsString::from("-DautoImplicit=false"),
        OsString::from("-M"),
        OsString::from(memory_mb.to_string()),
        OsString::from("-j"),
        OsString::from(lean_threads.max(1).to_string()),
        OsString::from("-R"),
        project_dir.as_os_str().to_os_string(),
        OsString::from("-o"),
        olean_path.as_os_str().to_os_string(),
        src_path.as_os_str().to_os_string(),
    ];
    let mut cmd = build_lean_command(
        sandbox,
        lean_bin,
        &lean_args,
        project_dir,
        build_dir,
        lean_path,
    );

    let timeout = Duration::from_secs(timeout_secs.max(10));
    let (status, stdout_buf, stderr_buf) = match pipes::run(&mut cmd, timeout) {
        Ok(Some(output)) => output,
        Ok(None) => {
            return Err((
                "infra_fault".to_owned(),
                "timeout".to_owned(),
                format!(
                    "module {} exceeded {}s compile timeout",
                    module.module_name,
                    timeout.as_secs()
                ),
            ));
        }
        Err(e) => {
            return Err((
                "infra_fault".to_owned(),
                "environment".to_owned(),
                format!("failed to run lean for {}: {e}", module.module_name),
            ));
        }
    };

    if !status.success() {
        return Err(classify_compile_failure(
            status,
            &module.module_name,
            &src_path,
            &module.rel_path,
            &stdout_buf,
            &stderr_buf,
        ));
    }

    if !module.is_audit {
        return Ok(None);
    }

    // Strictly parse the kernel audit verdict emitted by Audit.lean.
    let marker_line = stdout_buf
        .lines()
        .find_map(|line| line.trim().strip_prefix(AUDIT_MARKER))
        .ok_or_else(|| {
            (
                "failed".to_owned(),
                "proof_rejected".to_owned(),
                "Audit.lean exited 0 without PM_MULTI_MERGE_AUDIT_OK output".to_owned(),
            )
        })?;
    let parsed: AuditLine = serde_json::from_str(marker_line).map_err(|e| {
        (
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!("invalid PM_MULTI_MERGE_AUDIT_OK payload: {e}"),
        )
    })?;
    if parsed.target != expected_target {
        return Err((
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!(
                "Audit.lean target {:?} != expected {:?}",
                parsed.target, expected_target
            ),
        ));
    }
    if !are_standard_lean_axioms(&parsed.axioms) {
        return Err((
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!(
                "Audit.lean reported non-standard axioms: {:?}",
                parsed.axioms
            ),
        ));
    }
    Ok(Some(parsed.axioms))
}

pub fn sign_outcome(
    outcome: &VerifyOutcome,
    receipt_key: &str,
) -> Result<SignedMultiMergeReceipt, DomainError> {
    sign_multi_merge_receipt(&outcome.receipt_payload, receipt_key)
}

pub fn resolve_lean_path_from_lake(lake_bin: &Path, lake_dir: &Path) -> Result<String, String> {
    let out = Command::new(lake_bin)
        .env_remove(ENV_AUTH_TOKEN)
        .env_remove(ENV_RECEIPT_KEY)
        .current_dir(lake_dir)
        .args(["env", "/usr/bin/printenv", "LEAN_PATH"])
        .output()
        .map_err(|e| format!("run lake env printenv LEAN_PATH: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "lake env printenv LEAN_PATH failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let path = String::from_utf8_lossy(&out.stdout)
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_owned();
    if path.is_empty() {
        return Err("lake env printenv LEAN_PATH returned empty path".into());
    }
    Ok(path)
}

#[allow(dead_code)]
pub fn _touch_helpers() {
    let _ = node_rel_path(1);
}
