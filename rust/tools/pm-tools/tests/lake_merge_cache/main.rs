//! Integration and real-Lean regression tests for `pm-lake-merge` `.olean`
//! cache safety:
//! - Bare-metal default (`run-once` / `verify` without verifiable
//!   `--baseline-manifest-sha256`) disables cross-run persistent caching.
//! - Docker / explicit verified baseline (`--baseline-manifest-sha256` from
//!   `lake-manifest.json` + live environment fingerprint) enables warm reuse
//!   while keeping `Audit.lean` uncached.
//! - In-place baseline `.olean` or `lean` binary/version updates at the exact
//!   same path invalidate cached entries even when `--baseline-manifest-sha256`
//!   is unchanged.

mod project;
#[cfg(unix)]
mod unix_subprocess_tests;

use pm_domain::{MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode};
use project::{export_project, sample_baseline_ndjson};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_real_lean_bin() -> Option<PathBuf> {
    let is_runnable_lean = |path: &Path| {
        path.is_file()
            && Command::new(path)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
    };
    for env_key in ["PM_TEST_LEAN_BIN", "LEAN_BIN"] {
        if let Ok(val) = std::env::var(env_key) {
            let p = PathBuf::from(val);
            if is_runnable_lean(&p) {
                return Some(p);
            }
        }
    }
    let exe = if cfg!(windows) { "lean.exe" } else { "lean" };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe);
            if is_runnable_lean(&candidate) {
                return Some(candidate);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let candidate = PathBuf::from(home)
            .join(".elan")
            .join("toolchains")
            .join("leanprover--lean4---v4.36.0")
            .join("bin")
            .join(exe);
        if is_runnable_lean(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Real Lean 4 end-to-end regression verifying:
/// 1. Bare-metal default (no `--baseline-manifest-sha256`) stays cold.
/// 2. Verified baseline warms cache on run 1 and reuses non-audit `.olean`s on
///    run 2 while running `Audit.lean` fresh.
/// 3. Mutating `BaseLib.olean` in-place at the exact same `LEAN_PATH`
///    invalidates the cache even with the same `--baseline-manifest-sha256` and
///    causes real Lean to recompile and reject the now-invalid proof.
/// 4. Updating `BaseLib.olean` compatibly at the same path also invalidates the
///    cache and passes fresh verification.
#[test]
fn real_lean_cache_warm_hit_and_same_path_baseline_invalidation() {
    let require_lean = std::env::var("PROOFMESH_REQUIRE_TEST_LEAN").as_deref() == Ok("1");
    let Some(lean_bin) = find_real_lean_bin() else {
        if require_lean {
            panic!("PROOFMESH_REQUIRE_TEST_LEAN=1 but no real `lean` binary was found");
        }
        eprintln!("[skip] real Lean binary not found; skipping real_lean_cache regression");
        return;
    };

    let libdir_out = Command::new(&lean_bin)
        .arg("--print-libdir")
        .output()
        .expect("run lean --print-libdir");
    assert!(libdir_out.status.success());
    let lean_libdir = String::from_utf8_lossy(&libdir_out.stdout)
        .trim()
        .to_owned();

    let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("baseline");
    fs::create_dir_all(&base_dir).unwrap();
    let base_lean = base_dir.join("BaseLib.lean");
    let base_olean = base_dir.join("BaseLib.olean");

    let compile_base = |src: &str| {
        fs::write(&base_lean, src).unwrap();
        let st = Command::new(&lean_bin)
            .args([
                "-R",
                base_dir.to_str().unwrap(),
                "-o",
                base_olean.to_str().unwrap(),
                base_lean.to_str().unwrap(),
            ])
            .status()
            .expect("compile BaseLib.lean");
        assert!(st.success(), "BaseLib.lean failed to compile");
    };
    compile_base("def baselineVal : Nat := 1\n");

    let ndjson = tmp.path().join("task.ndjson");
    let project_dir = tmp.path().join("project");
    fs::write(&ndjson, sample_baseline_ndjson("L-real-lean-cache")).unwrap();
    export_project(bin, &ndjson, &project_dir);

    let sep = if cfg!(windows) { ";" } else { ":" };
    let lean_path = format!("{}{sep}{lean_libdir}", base_dir.display());
    let cache_dir = tmp.path().join("cache");
    let verified_sha = "c".repeat(64);

    let run_real_verify = |build_name: &str, extra: &[&str]| -> (bool, Value) {
        let build_dir = tmp.path().join(build_name);
        let outcome_path = tmp.path().join(format!("{build_name}.outcome.json"));
        let mut cmd = Command::new(bin);
        cmd.args([
            "verify",
            "--project-dir",
            project_dir.to_str().unwrap(),
            "--build-dir",
            build_dir.to_str().unwrap(),
            "--lean-bin",
            lean_bin.to_str().unwrap(),
            "--lean-path",
            &lean_path,
            "--sandbox",
            "direct-unsafe",
            "--outcome-out",
            outcome_path.to_str().unwrap(),
        ]);
        cmd.args(extra);
        let out = cmd.output().unwrap();
        let val: Value = serde_json::from_slice(&fs::read(&outcome_path).unwrap()).unwrap();
        (out.status.success(), val)
    };

    // 1. Bare-metal unverified run (no --baseline-manifest-sha256): cold even on repeat.
    let (ok0, v0) = run_real_verify(
        "real_unverified",
        &["--cache-dir", cache_dir.to_str().unwrap()],
    );
    assert!(ok0, "unverified cold build failed: {v0}");
    assert_eq!(v0["modules_cached"].as_u64(), Some(0));

    // 2. Verified cold build -> warm build hits cache (3 cached, Audit fresh).
    let (ok1, v1) = run_real_verify(
        "real_cold",
        &[
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--baseline-manifest-sha256",
            &verified_sha,
        ],
    );
    assert!(ok1, "verified cold build failed: {v1}");
    assert_eq!(v1["modules_cached"].as_u64(), Some(0));

    let (ok2, v2) = run_real_verify(
        "real_warm",
        &[
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--baseline-manifest-sha256",
            &verified_sha,
        ],
    );
    assert!(ok2, "verified warm build failed: {v2}");
    assert_eq!(v2["modules_cached"].as_u64(), Some(3));

    // 3. Mutate BaseLib.lean in-place at the exact same path so `baselineVal`
    //    becomes 2 (invalidating `theorem demo_root : baselineVal = 1 := by rfl`).
    //    Even with the SAME --baseline-manifest-sha256 and --lean-path, cache
    //    MUST miss and real Lean MUST reject the proof!
    compile_base("def baselineVal : Nat := 2\n");
    let (ok3, v3) = run_real_verify(
        "real_mutated_invalid",
        &[
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--baseline-manifest-sha256",
            &verified_sha,
        ],
    );
    assert!(
        !ok3,
        "stale cache must NOT let invalidated proof pass: {v3}"
    );
    assert_eq!(v3["modules_cached"].as_u64(), Some(0));
    assert_eq!(v3["receipt_payload"]["outcome"].as_str(), Some("failed"));
    assert_eq!(
        v3["receipt_payload"]["failure_class"].as_str(),
        Some("proof_rejected")
    );

    // 4. Compatible in-place baseline update also invalidates cache and passes fresh.
    compile_base("def baselineVal : Nat := 1\ntheorem baselineExtra : True := trivial\n");
    let (ok4, v4) = run_real_verify(
        "real_mutated_compatible",
        &[
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--baseline-manifest-sha256",
            &verified_sha,
        ],
    );
    assert!(ok4, "compatible baseline rebuild should pass fresh: {v4}");
    assert_eq!(v4["modules_cached"].as_u64(), Some(0));
    assert_eq!(v4["receipt_payload"]["outcome"].as_str(), Some("passed"));

    // 5. P0 soundness regression (real Lean 4, matching actual `render_node_module`
    //    namespaces & binder conventions and keeping the same frozen root statement):
    //    Node_n1 (`def _root_.sneak : Nat := 1`) -> Node_n2 (uses `n1`, does not
    //    reference `sneak`; `.olean` bytes stay identical when `sneak` changes)
    //    -> Node_n3 (`theorem h3 : _root_.sneak = 1 := by rfl`)
    //    -> Node_n4 (root, `deps = [n1, n3]`, same `theorem demo_root : True`).
    //    After warming the cache, mutating `sneak` to `2` and proving `True` via
    //    `False.elim (Nat.noConfusion (n3 : (2 : Nat) = 1))` MUST observe
    //    byte-identical `Node_n2.olean` yet invalidate `Node_n3` (0 cached) and
    //    reject with `failed/proof_rejected`!
    let transitive_ndjson = |merge_version: i32, sneak_val: u32, root_body: &str| {
        let header = MultiMergeExportFrame::Header(MultiMergeExportHeader {
            format_version: 1,
            task_id: "L-real-transitive-soundness".into(),
            merge_version,
            module_name: "Demo.TransitiveSoundness".into(),
            frozen_statement: "theorem demo_root : True".into(),
            imports: vec!["Init".into()],
            allowed_imports: vec!["Init".into()],
            shared_prelude: String::new(),
        });
        let n1 = MultiMergeExportFrame::Node(MultiMergeExportNode {
            id: "n1".into(),
            seq: 1,
            root: false,
            statement: "theorem h1 : True".into(),
            imports: vec!["Init".into()],
            deps: vec![],
            children: vec![],
            body: Some("by trivial".into()),
            helpers: format!("def _root_.sneak : Nat := {sneak_val}"),
            decomposed: false,
        });
        let n2 = MultiMergeExportFrame::Node(MultiMergeExportNode {
            id: "n2".into(),
            seq: 2,
            root: false,
            statement: "theorem h2 : True".into(),
            imports: vec!["Init".into()],
            deps: vec!["n1".into()],
            children: vec![],
            body: Some("by exact n1".into()),
            helpers: String::new(),
            decomposed: false,
        });
        let n3 = MultiMergeExportFrame::Node(MultiMergeExportNode {
            id: "n3".into(),
            seq: 3,
            root: false,
            statement: "theorem h3 : _root_.sneak = 1".into(),
            imports: vec!["Init".into()],
            deps: vec!["n2".into()],
            children: vec![],
            body: Some("by rfl".into()),
            helpers: String::new(),
            decomposed: false,
        });
        let n4 = MultiMergeExportFrame::Node(MultiMergeExportNode {
            id: "n4".into(),
            seq: 4,
            root: true,
            statement: "theorem demo_root : True".into(),
            imports: vec!["Init".into()],
            deps: vec!["n1".into(), "n3".into()],
            children: vec![],
            body: Some(root_body.into()),
            helpers: String::new(),
            decomposed: false,
        });
        [header, n1, n2, n3, n4]
            .iter()
            .map(|f| serde_json::to_string(f).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };

    let trans_nd1 = tmp.path().join("trans_v1.ndjson");
    let trans_proj1 = tmp.path().join("trans_proj1");
    fs::write(&trans_nd1, transitive_ndjson(1, 1, "by exact n1")).unwrap();
    export_project(bin, &trans_nd1, &trans_proj1);

    let run_proj = |proj: &Path, build_name: &str| -> (bool, Value, PathBuf) {
        let build_dir = tmp.path().join(build_name);
        let outcome_path = tmp.path().join(format!("{build_name}.outcome.json"));
        let out = Command::new(bin)
            .args([
                "verify",
                "--project-dir",
                proj.to_str().unwrap(),
                "--build-dir",
                build_dir.to_str().unwrap(),
                "--lean-bin",
                lean_bin.to_str().unwrap(),
                "--lean-path",
                &lean_path,
                "--sandbox",
                "direct-unsafe",
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &verified_sha,
                "--outcome-out",
                outcome_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        let val: Value = serde_json::from_slice(&fs::read(&outcome_path).unwrap()).unwrap();
        (out.status.success(), val, build_dir)
    };

    let (ok_t1, vt1, tb1) = run_proj(&trans_proj1, "trans_build1");
    assert!(ok_t1, "transitive cold build v1 failed: {vt1}");
    assert_eq!(vt1["receipt_payload"]["outcome"].as_str(), Some("passed"));

    let trans_nd2 = tmp.path().join("trans_v2.ndjson");
    let trans_proj2 = tmp.path().join("trans_proj2");
    fs::write(
        &trans_nd2,
        transitive_ndjson(
            2,
            2,
            "by have h : (2 : Nat) = 1 := n3; exact False.elim (Nat.noConfusion h)",
        ),
    )
    .unwrap();
    export_project(bin, &trans_nd2, &trans_proj2);

    let (ok_t2, vt2, tb2) = run_proj(&trans_proj2, "trans_build2");
    assert_eq!(
        fs::read(tb1.join("ProofMeshTask/Node_n2.olean")).unwrap(),
        fs::read(tb2.join("ProofMeshTask/Node_n2.olean")).unwrap(),
        "expected Node_n2.olean to remain byte-identical across sneak 1 -> 2"
    );
    assert!(
        !ok_t2,
        "P0 soundness violation: stale transitive cache allowed proving False: {vt2}"
    );
    // Only the unchanged, node-independent `ProofMeshTask.Contract` hits cache (1);
    // Node_n1, Node_n2, and Node_n3 all miss and Node_n3 rejects.
    assert_eq!(vt2["modules_cached"].as_u64(), Some(1));
    assert_eq!(vt2["receipt_payload"]["outcome"].as_str(), Some("failed"));
    assert_eq!(
        vt2["receipt_payload"]["failure_class"].as_str(),
        Some("proof_rejected")
    );
}
