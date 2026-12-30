use pm_domain::{MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode};
use std::path::Path;
use std::process::Command;

pub(super) fn sample_baseline_ndjson(task_id: &str) -> String {
    let header = MultiMergeExportFrame::Header(MultiMergeExportHeader {
        format_version: 1,
        task_id: task_id.into(),
        merge_version: 1,
        module_name: "Demo.Cache".into(),
        frozen_statement: "theorem demo_root : baselineVal = 1".into(),
        imports: vec!["Init".into(), "BaseLib".into()],
        allowed_imports: vec!["Init".into(), "BaseLib".into()],
        shared_prelude: String::new(),
    });
    let node = MultiMergeExportFrame::Node(MultiMergeExportNode {
        id: "root".into(),
        seq: 1,
        root: true,
        statement: "theorem demo_root : baselineVal = 1".into(),
        imports: vec!["Init".into(), "BaseLib".into()],
        deps: vec![],
        children: vec![],
        body: Some("by rfl".into()),
        helpers: String::new(),
        decomposed: false,
    });
    format!(
        "{}\n{}\n",
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&node).unwrap()
    )
}

pub(super) fn export_project(bin: &str, ndjson: &Path, project_dir: &Path) {
    let out = Command::new(bin)
        .args([
            "export",
            "--input",
            ndjson.to_str().unwrap(),
            "--out-dir",
            project_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
