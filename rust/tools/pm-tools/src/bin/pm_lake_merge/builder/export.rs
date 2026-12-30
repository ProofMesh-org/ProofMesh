use super::{DagNodeSpec, DagSpec, ExportOptions};
use pm_domain::{MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeTopologyNode};
use pm_service::verifier::assembly::multi_file::{
    node_module_name, render_audit_module, render_contract_module, render_lakefile_toml,
    render_node_module, render_root_module, render_shared_module, validate_and_order_topology,
    MultiFileManifestBuilder, MultiFileManifestSummary, MultiFileTaskPlan, TASK_PACKAGE_NAME,
};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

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
