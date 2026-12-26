use super::sandbox::{build_lean_command, SandboxConfig, ENV_AUTH_TOKEN, ENV_RECEIPT_KEY};
use pm_domain::{
    are_standard_lean_axioms, DomainError, MultiMergeExportFrame, MultiMergeExportHeader,
    MultiMergeReceiptPayload, MultiMergeTopologyNode, SignedMultiMergeReceipt,
};
use pm_service::verifier::assembly::multi_file::{
    node_module_name, node_rel_path, render_audit_module, render_lakefile_toml, render_node_module,
    render_root_module, render_shared_module, sha256_hex, validate_and_order_topology,
    MultiFileManifestBuilder, MultiFileManifestSummary, MultiFileTaskPlan, TASK_PACKAGE_NAME,
};
use pm_service::verifier::multi_merge::sign_multi_merge_receipt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wait_timeout::ChildExt;

pub const DEFAULT_TOOLCHAIN: &str = "leanprover/lean4:v4.36.0";
const AUDIT_MARKER: &str = "PM_MULTI_MERGE_AUDIT_OK ";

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub receipt_payload: MultiMergeReceiptPayload,
    pub modules_compiled: usize,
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
    let mut dag_modules: Vec<DagNodeSpec> = Vec::with_capacity(topology.len() + 3);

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

/// Verifies every file on disk matches `manifest.json`, compiles the full
/// module DAG in parallel topological order with `-DautoImplicit=false` inside
/// the configured sandbox (with `build_dir` strictly outside `project_dir` so
/// `project_dir` stays read-only), and parses the kernel audit verdict from
/// `ProofMeshTask/Audit.lean`.
pub fn verify_exported_project(
    project_dir: &Path,
    build_dir: &Path,
    opts: &VerifyOptions,
) -> Result<VerifyOutcome, String> {
    let started = Instant::now();
    let project_canon = fs::canonicalize(project_dir)
        .map_err(|e| format!("canonicalize project_dir {}: {e}", project_dir.display()))?;
    fs::create_dir_all(build_dir.join(TASK_PACKAGE_NAME))
        .map_err(|e| format!("create build dir {}: {e}", build_dir.display()))?;
    let build_canon = fs::canonicalize(build_dir)
        .map_err(|e| format!("canonicalize build_dir {}: {e}", build_dir.display()))?;
    if build_canon.starts_with(&project_canon) || project_canon.starts_with(&build_canon) {
        return Err(
            "build_dir must be separate from project_dir so project sources remain strictly read-only"
                .into(),
        );
    }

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

    let effective_lean_path = if opts.base_lean_path.trim().is_empty() {
        build_canon.display().to_string()
    } else {
        format!("{}:{}", build_canon.display(), opts.base_lean_path.trim())
    };

    // Build Kahn DAG scheduler state.
    let total = dag.modules.len();
    let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, m) in dag.modules.iter().enumerate() {
        by_name.insert(m.module_name.clone(), idx);
    }
    let mut in_degree = vec![0usize; total];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); total];
    for (idx, m) in dag.modules.iter().enumerate() {
        for dep in &m.deps {
            let &dep_idx = by_name
                .get(dep)
                .ok_or_else(|| format!("dag.json missing dependency {dep}"))?;
            dependents[dep_idx].push(idx);
            in_degree[idx] += 1;
        }
    }

    struct Scheduler {
        ready: VecDeque<usize>,
        in_degree: Vec<usize>,
        active: usize,
        completed: usize,
        failure: Option<(String, String, String)>, // (outcome, failure_class, detail)
        audit_axioms: Option<Vec<String>>,
    }

    let mut ready = VecDeque::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.push_back(idx);
        }
    }

    let shared = Arc::new((
        Mutex::new(Scheduler {
            ready,
            in_degree,
            active: 0,
            completed: 0,
            failure: None,
            audit_axioms: None,
        }),
        std::sync::Condvar::new(),
    ));

    let workers = opts.jobs.max(1).min(total.max(1));
    let modules = Arc::new(dag.modules);
    let dependents = Arc::new(dependents);
    let target_name = Arc::new(manifest.target.clone());
    let project_dir_arc = Arc::new(project_canon.clone());
    let build_dir_arc = Arc::new(build_canon);
    let lean_path_arc = Arc::new(effective_lean_path);
    let sandbox_arc = Arc::new(opts.sandbox.clone());

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let shared = Arc::clone(&shared);
        let modules = Arc::clone(&modules);
        let dependents = Arc::clone(&dependents);
        let target_name = Arc::clone(&target_name);
        let project_dir = Arc::clone(&project_dir_arc);
        let build_dir = Arc::clone(&build_dir_arc);
        let lean_path = Arc::clone(&lean_path_arc);
        let sandbox = Arc::clone(&sandbox_arc);
        let lean_bin = opts.lean_bin.clone();
        let lean_threads = opts.lean_threads;
        let memory_mb = opts.memory_mb;
        let timeout_secs = opts.module_timeout_secs;

        handles.push(std::thread::spawn(move || loop {
            let next_idx = {
                let (lock, cvar) = &*shared;
                let mut st = lock.lock().unwrap();
                loop {
                    if st.failure.is_some() {
                        return;
                    }
                    if let Some(idx) = st.ready.pop_front() {
                        st.active += 1;
                        break Some(idx);
                    }
                    if st.active == 0 {
                        break None;
                    }
                    st = cvar.wait(st).unwrap();
                }
            };
            let Some(idx) = next_idx else { return };
            let m = &modules[idx];
            let res = compile_one_module(
                &sandbox,
                &lean_bin,
                &lean_path,
                &project_dir,
                &build_dir,
                m,
                &target_name,
                lean_threads,
                memory_mb,
                timeout_secs,
            );

            let (lock, cvar) = &*shared;
            let mut st = lock.lock().unwrap();
            st.active -= 1;
            match res {
                Ok(maybe_axioms) => {
                    st.completed += 1;
                    if let Some(ax) = maybe_axioms {
                        st.audit_axioms = Some(ax);
                    }
                    if st.completed % 250 == 0 || m.is_audit {
                        eprintln!(
                            "[pm-lake-merge] compiled {}/{total} ({})",
                            st.completed, m.module_name
                        );
                    }
                    for &dep_idx in &dependents[idx] {
                        st.in_degree[dep_idx] -= 1;
                        if st.in_degree[dep_idx] == 0 {
                            st.ready.push_back(dep_idx);
                        }
                    }
                }
                Err(fail) => {
                    if st.failure.is_none() {
                        st.failure = Some(fail);
                    }
                }
            }
            cvar.notify_all();
        }));
    }

    for h in handles {
        h.join().map_err(|_| "worker thread panicked".to_owned())?;
    }

    // Defense-in-depth post-compile integrity re-check of source files on disk.
    verify_manifest_files_on_disk(&project_canon, &manifest)?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let st = shared.0.lock().unwrap();
    let (outcome, failure_class, axioms, detail) = if let Some((out, fc, det)) = st.failure.clone()
    {
        (out, Some(fc), Vec::new(), Some(det))
    } else if st.completed != total {
        (
            "infra_fault".to_owned(),
            Some("environment".to_owned()),
            Vec::new(),
            Some(format!(
                "DAG scheduler exited with {}/{total} modules compiled",
                st.completed
            )),
        )
    } else if let Some(ax) = st.audit_axioms.clone() {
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
        modules_compiled: st.completed,
        modules_total: total,
    })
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

    let mut child = cmd.spawn().map_err(|e| {
        (
            "infra_fault".to_owned(),
            "environment".to_owned(),
            format!("failed to spawn lean for {}: {e}", module.module_name),
        )
    })?;

    let status = match child.wait_timeout(Duration::from_secs(timeout_secs.max(10))) {
        Ok(Some(st)) => st,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err((
                "infra_fault".to_owned(),
                "timeout".to_owned(),
                format!(
                    "module {} exceeded {timeout_secs}s compile timeout",
                    module.module_name
                ),
            ));
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err((
                "infra_fault".to_owned(),
                "environment".to_owned(),
                format!("wait failed for {}: {e}", module.module_name),
            ));
        }
    };

    let mut stdout_buf = String::new();
    let mut stderr_buf = String::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut out, &mut stdout_buf);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut err, &mut stderr_buf);
    }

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

/// Fail-safe classification of a non-zero Lean / sandbox exit status.
///
/// Mirrors `ProofMesh-Verifier` (`pm-executor/src/probe.rs`): ONLY exits with
/// positive Lean source-error diagnostics (`<file>:<line>:<col>: error`) and
/// zero sandbox/loader/environment failure signatures may return
/// `("failed", "proof_rejected")`. Any `bwrap:` failure, missing executable,
/// broken `LEAN_PATH` / `.olean`, dynamic loader error, signal kill, OOM, or
/// unclassified non-zero exit fails safe as `infra_fault` so deployment issues
/// NEVER terminate valid tasks into `MERGE_FAILED`.
fn classify_compile_failure(
    status: std::process::ExitStatus,
    module_name: &str,
    src_path: &Path,
    rel_path: &str,
    stdout_buf: &str,
    stderr_buf: &str,
) -> (String, String, String) {
    let combined = format!("{stderr_buf}\n{stdout_buf}");
    let low = combined.to_lowercase();
    let snippet: String = combined.trim().chars().take(1200).collect();

    // 1. Signal kill / OOM / memory abort -> infra_fault/resource_limit.
    if status.code().is_none()
        || matches!(status.code(), Some(137))
        || (matches!(status.code(), Some(134))
            && (low.contains("memory_exception") || low.contains("std::bad_alloc")))
        || low.contains("out of memory")
        || low.contains("std::bad_alloc")
        || low.contains("excessive memory consumption")
        || low.contains("resource temporarily unavailable")
    {
        return (
            "infra_fault".to_owned(),
            "resource_limit".to_owned(),
            format!("module {module_name} hit resource limit ({status}): {snippet}"),
        );
    }

    // 2. Sandbox / launcher / dynamic loader / LEAN_PATH environment failure -> infra_fault/environment.
    let is_env_failure = matches!(status.code(), Some(126 | 127))
        || stderr_buf
            .lines()
            .any(|line| line.trim_start().starts_with("bwrap:"))
        || low.contains("error while loading shared libraries")
        || low.contains("cannot open shared object file")
        || low.contains("unknown module prefix")
        || low.contains("not found in the lean_path")
        || low.contains("incompatible header")
        || (low.contains("object file '") && low.contains("does not exist"));
    if is_env_failure {
        return (
            "infra_fault".to_owned(),
            "environment".to_owned(),
            format!("module {module_name} hit sandbox/environment failure ({status}): {snippet}"),
        );
    }

    // 3. Require explicit Lean 4 source/kernel error diagnostic on this module
    //    before emitting terminal `failed/proof_rejected`.
    if has_lean_source_error(src_path, rel_path, stdout_buf, stderr_buf) {
        return (
            "failed".to_owned(),
            "proof_rejected".to_owned(),
            format!("module {module_name} failed ({status}): {snippet}"),
        );
    }

    // 4. Unclassified non-zero exit (e.g. sandbox wrapper error without `bwrap:`
    //    prefix) fails safe to `infra_fault/environment`.
    (
        "infra_fault".to_owned(),
        "environment".to_owned(),
        format!(
            "module {module_name} exited non-zero without Lean source diagnostic ({status}): {snippet}"
        ),
    )
}

/// Checks whether Lean emitted a structured `<file>:<line>:<col>: error`
/// diagnostic referencing `src_path` / `rel_path` (matching
/// `pm-executor/src/probe.rs::has_source_error`).
fn has_lean_source_error(
    src_path: &Path,
    rel_path: &str,
    stdout_buf: &str,
    stderr_buf: &str,
) -> bool {
    let src_str = src_path.to_string_lossy();
    let file_name = src_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    stdout_buf.lines().chain(stderr_buf.lines()).any(|line| {
        let trimmed = line.trim_start();
        let rest = if let Some(r) = trimmed.strip_prefix(src_str.as_ref()) {
            r
        } else if let Some(r) = trimmed.strip_prefix(rel_path) {
            r
        } else if let Some(ref fname) = file_name {
            if let Some(pos) = trimmed.find(fname.as_str()) {
                &trimmed[pos + fname.len()..]
            } else {
                return false;
            }
        } else {
            return false;
        };
        let Some(after_colon) = rest.strip_prefix(':') else {
            return false;
        };
        let mut fields = after_colon.splitn(3, ':');
        let line_no = fields.next().unwrap_or("");
        let col_no = fields.next().unwrap_or("");
        let message = fields.next().unwrap_or("");
        [line_no, col_no]
            .iter()
            .all(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
            && message.strip_prefix(" error").is_some_and(|tail| {
                tail.is_empty()
                    || matches!(
                        tail.as_bytes().first(),
                        Some(b':') | Some(b'(') | Some(b' ')
                    )
            })
    })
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

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: u32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code)
    }

    #[test]
    fn classify_failure_fails_safe_on_sandbox_or_env_errors_and_detects_real_lean_errors() {
        let src = Path::new("/tmp/proj/ProofMeshTask/Node_n1.lean");
        let rel = "ProofMeshTask/Node_n1.lean";

        // 1. bwrap mount/exec error -> infra_fault/environment (NEVER proof_rejected).
        let (out, fc, _) = classify_compile_failure(
            exit_status(1),
            "ProofMeshTask.Node_n1",
            src,
            rel,
            "",
            "bwrap: Can't bind /tmp/work/build: Permission denied\n",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

        // 2. Exit 127 / 126 -> infra_fault/environment.
        for code in [126, 127] {
            let (out, fc, _) = classify_compile_failure(
                exit_status(code),
                "ProofMeshTask.Node_n1",
                src,
                rel,
                "",
                "exec failed",
            );
            assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));
        }

        // 3. Empty/unclassified non-zero exit -> infra_fault/environment.
        let (out, fc, _) =
            classify_compile_failure(exit_status(1), "ProofMeshTask.Node_n1", src, rel, "", "");
        assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

        // 4. Missing Mathlib / broken LEAN_PATH -> infra_fault/environment.
        let (out, fc, _) = classify_compile_failure(
            exit_status(1),
            "ProofMeshTask.Node_n1",
            src,
            rel,
            "/tmp/proj/ProofMeshTask/Node_n1.lean:1:0: error: unknown module prefix 'Mathlib'\n",
            "",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("infra_fault", "environment"));

        // 5. Genuine Lean 4 proof error -> failed/proof_rejected.
        let (out, fc, _) = classify_compile_failure(
            exit_status(1),
            "ProofMeshTask.Node_n1",
            src,
            rel,
            "/tmp/proj/ProofMeshTask/Node_n1.lean:12:4: error: type mismatch\n",
            "",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));

        // 6. Lean 4.36 error(tag) format -> failed/proof_rejected.
        let (out, fc, _) = classify_compile_failure(
            exit_status(1),
            "ProofMeshTask.Node_n1",
            src,
            rel,
            "/tmp/proj/ProofMeshTask/Node_n1.lean:12:4: error(lean.unknownIdentifier): unknown identifier 'x'\n",
            "",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));

        // 7. Audit.lean non-standard axiom throwError -> failed/proof_rejected.
        let audit_src = Path::new("/tmp/proj/ProofMeshTask/Audit.lean");
        let (out, fc, _) = classify_compile_failure(
            exit_status(1),
            "ProofMeshTask.Audit",
            audit_src,
            "ProofMeshTask/Audit.lean",
            "/tmp/proj/ProofMeshTask/Audit.lean:14:2: error: non-standard axiom sorryAx\n",
            "",
        );
        assert_eq!((out.as_str(), fc.as_str()), ("failed", "proof_rejected"));
    }
}
