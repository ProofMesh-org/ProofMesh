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

use pm_domain::{MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn sample_baseline_ndjson(task_id: &str) -> String {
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

fn export_project(bin: &str, ndjson: &Path, project_dir: &Path) {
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

#[cfg(unix)]
mod unix_subprocess_tests {
    use super::*;
    use pm_domain::{MultiMergePendingTask, MultiMergeSettleResponse, SignedMultiMergeReceipt};
    use pm_service::verifier::verify_multi_merge_receipt;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};
    use std::thread;

    const SYNTHETIC_TOKEN: &str = "SYNTHETIC_CACHE_TEST_TOKEN_0123456789abcdef";
    const SYNTHETIC_KEY: &str = "SYNTHETIC_CACHE_TEST_KEY_fedcba9876543210";

    fn write_mock_lean(path: &Path, version_line: &str) {
        let script = format!(
            r#"#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "--version" ]; then
    echo '{version_line}'
    exit 0
  fi
done
out=""
src=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -M|-j|-R) shift 2 ;;
    -*) shift 1 ;;
    *) src="$1"; shift 1 ;;
  esac
done
if [ -n "$out" ]; then
  mkdir -p "$(dirname "$out")"
  printf 'mock-olean:%s\n' "$src" > "$out"
fi
case "$src" in
  */Audit.lean)
    echo 'PM_MULTI_MERGE_AUDIT_OK {{"target":"demo_root","axioms":["propext"]}}'
    ;;
esac
"#
        );
        fs::write(path, script).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn run_verify_json(
        bin: &str,
        project_dir: &Path,
        build_dir: &Path,
        lean_bin: &Path,
        lean_path: &str,
        extra_args: &[&str],
    ) -> Value {
        let outcome_path = build_dir.with_extension("outcome.json");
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
            lean_path,
            "--sandbox",
            "direct-unsafe",
            "--outcome-out",
            outcome_path.to_str().unwrap(),
        ]);
        cmd.args(extra_args);
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "verify failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&fs::read(&outcome_path).unwrap()).unwrap()
    }

    fn serve_two_cycles(ndjson: String) -> (String, thread::JoinHandle<Vec<Value>>) {
        let pending = vec![MultiMergePendingTask {
            task_id: "L-cache-daemon".into(),
            module_name: "Demo.Cache".into(),
            merge_version: 1,
            status: "ACTIVE".into(),
            node_count: 1,
            estimated_bytes: 256,
        }];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let settled = Arc::new(Mutex::new(Vec::<Value>::new()));
        let settled_srv = Arc::clone(&settled);
        let handle = thread::spawn(move || {
            // 2 cycles x 3 requests = 6 requests (GET tasks, GET export, POST settle).
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");

                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let trimmed = h.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body).unwrap();
                }

                let (status, ctype, resp_body) = match (method, path) {
                    ("GET", "/internal/multi-merge/tasks") => (
                        "200 OK",
                        "application/json",
                        serde_json::json!({ "tasks": pending }).to_string(),
                    ),
                    ("GET", p)
                        if p.starts_with("/internal/multi-merge/tasks/L-cache-daemon/export") =>
                    {
                        ("200 OK", "application/x-ndjson", ndjson.clone())
                    }
                    ("POST", "/internal/multi-merge/tasks/L-cache-daemon/settle") => {
                        let signed: SignedMultiMergeReceipt =
                            serde_json::from_slice(&body).unwrap();
                        let payload =
                            verify_multi_merge_receipt(&signed, SYNTHETIC_KEY, &[]).unwrap();
                        settled_srv
                            .lock()
                            .unwrap()
                            .push(serde_json::to_value(&payload).unwrap());
                        (
                            "200 OK",
                            "application/json",
                            serde_json::to_string(&MultiMergeSettleResponse {
                                ok: true,
                                applied: true,
                                task_id: payload.task_id,
                                merge_version: payload.merge_version,
                                status: "PREFLIGHT_PASSED".into(),
                                manifest_sha256: payload.manifest_sha256,
                            })
                            .unwrap(),
                        )
                    }
                    _ => ("404 Not Found", "application/json", "{}".into()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(resp_body.as_bytes()).unwrap();
            }
            settled_srv.lock().unwrap().clone()
        });
        (addr, handle)
    }

    #[test]
    fn bare_metal_default_disables_cache_while_verified_baseline_invalidates_on_same_path_change() {
        let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
        let tmp = tempfile::tempdir().unwrap();
        let ndjson = tmp.path().join("task.ndjson");
        let project_dir = tmp.path().join("project");
        let base_dir = tmp.path().join("baseline");
        let mock_lean = tmp.path().join("mock-lean.sh");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(&ndjson, sample_baseline_ndjson("L-cache-verify")).unwrap();
        fs::write(base_dir.join("BaseLib.olean"), b"baseline-olean-v1").unwrap();
        write_mock_lean(&mock_lean, "Lean (version 4.36.0, commit 1111111, Release)");
        export_project(bin, &ndjson, &project_dir);

        let lean_path = base_dir.to_str().unwrap();
        let cache_dir = tmp.path().join("olean-cache");
        let valid_baseline = "a".repeat(64);
        let zero_baseline = "0".repeat(64);

        // 1. Bare-metal verify with --cache-dir but NO --baseline-manifest-sha256
        //    (and with explicit all-zero baseline): MUST fall back to cold builds!
        for (idx, extra) in [
            vec!["--cache-dir", cache_dir.to_str().unwrap()],
            vec![
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &zero_baseline,
            ],
        ]
        .iter()
        .enumerate()
        {
            let v = run_verify_json(
                bin,
                &project_dir,
                &tmp.path().join(format!("build_unverified_{idx}")),
                &mock_lean,
                lean_path,
                extra,
            );
            assert_eq!(v["modules_cached"].as_u64(), Some(0));
            assert!(
                !cache_dir.exists(),
                "unverified run must not populate cache"
            );
        }

        // 2. Verified baseline: cold build populates cache; warm build reuses
        //    Contract + Node_n1 + Root (3 cached) while Audit.lean still runs fresh.
        let v_cold = run_verify_json(
            bin,
            &project_dir,
            &tmp.path().join("build_cold"),
            &mock_lean,
            lean_path,
            &[
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &valid_baseline,
            ],
        );
        assert_eq!(v_cold["modules_cached"].as_u64(), Some(0));
        assert_eq!(v_cold["modules_total"].as_u64(), Some(4));

        let v_warm = run_verify_json(
            bin,
            &project_dir,
            &tmp.path().join("build_warm"),
            &mock_lean,
            lean_path,
            &[
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &valid_baseline,
            ],
        );
        assert_eq!(v_warm["modules_cached"].as_u64(), Some(3));
        assert_eq!(v_warm["modules_compiled"].as_u64(), Some(4));

        // 3. Same-path baseline `.olean` mutation with the EXACT SAME
        //    --lean-path and --baseline-manifest-sha256 -> cache MUST miss!
        fs::write(base_dir.join("BaseLib.olean"), b"baseline-olean-v2").unwrap();
        let v_after_base_change = run_verify_json(
            bin,
            &project_dir,
            &tmp.path().join("build_after_base_change"),
            &mock_lean,
            lean_path,
            &[
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &valid_baseline,
            ],
        );
        assert_eq!(
            v_after_base_change["modules_cached"].as_u64(),
            Some(0),
            "in-place baseline .olean update at same path must invalidate cache"
        );

        // 4. Same-path `lean --version` change -> cache MUST miss!
        write_mock_lean(&mock_lean, "Lean (version 4.36.1, commit 2222222, Release)");
        let v_after_lean_change = run_verify_json(
            bin,
            &project_dir,
            &tmp.path().join("build_after_lean_change"),
            &mock_lean,
            lean_path,
            &[
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--baseline-manifest-sha256",
                &valid_baseline,
            ],
        );
        assert_eq!(
            v_after_lean_change["modules_cached"].as_u64(),
            Some(0),
            "in-place lean version update at same path must invalidate cache"
        );
    }

    #[test]
    fn run_once_bare_metal_default_stays_cold_while_verified_baseline_enables_default_cache() {
        let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
        let tmp = tempfile::tempdir().unwrap();
        let token_file = tmp.path().join("tok");
        let key_file = tmp.path().join("key");
        let base_dir = tmp.path().join("baseline");
        let mock_lean = tmp.path().join("mock-lean.sh");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(&token_file, format!("{SYNTHETIC_TOKEN}\n")).unwrap();
        fs::write(&key_file, format!("{SYNTHETIC_KEY}\n")).unwrap();
        fs::write(base_dir.join("BaseLib.olean"), b"baseline-olean-v1").unwrap();
        write_mock_lean(&mock_lean, "Lean (version 4.36.0, commit 1111111, Release)");

        let ndjson_str = sample_baseline_ndjson("L-cache-daemon");

        // A. Bare-metal default (no --baseline-manifest-sha256, no --cache-dir):
        //    both runs MUST stay cold (modules_cached == 0) and leave no cache dir.
        let bare_work = tmp.path().join("bare-work");
        let (addr_a, srv_a) = serve_two_cycles(ndjson_str.clone());
        for run_idx in 0..2 {
            let out = Command::new(bin)
                .args([
                    "run-once",
                    "--host-url",
                    &format!("http://{addr_a}"),
                    "--work-dir",
                    bare_work.to_str().unwrap(),
                    "--token-file",
                    token_file.to_str().unwrap(),
                    "--receipt-key-file",
                    key_file.to_str().unwrap(),
                    "--lean-bin",
                    mock_lean.to_str().unwrap(),
                    "--lean-path",
                    base_dir.to_str().unwrap(),
                    "--sandbox",
                    "direct-unsafe",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "bare-metal run {run_idx} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                stdout.contains("\"modules_cached\":0"),
                "bare-metal default run {run_idx} must not reuse cache: {stdout}"
            );
        }
        assert_eq!(srv_a.join().unwrap().len(), 2);
        assert!(
            !bare_work.join("olean-cache").exists(),
            "bare-metal default without baseline sha must not create olean-cache"
        );

        // B. Verified baseline (like Docker entrypoint passing --baseline-manifest-sha256):
        //    default <work-dir>/olean-cache warms on run 1 and hits on run 2.
        let docker_work = tmp.path().join("docker-work");
        let (addr_b, srv_b) = serve_two_cycles(ndjson_str);
        let verified_sha = "b".repeat(64);
        let mut cached_counts = Vec::new();
        for run_idx in 0..2 {
            let out = Command::new(bin)
                .args([
                    "run-once",
                    "--host-url",
                    &format!("http://{addr_b}"),
                    "--work-dir",
                    docker_work.to_str().unwrap(),
                    "--token-file",
                    token_file.to_str().unwrap(),
                    "--receipt-key-file",
                    key_file.to_str().unwrap(),
                    "--lean-bin",
                    mock_lean.to_str().unwrap(),
                    "--lean-path",
                    base_dir.to_str().unwrap(),
                    "--baseline-manifest-sha256",
                    &verified_sha,
                    "--sandbox",
                    "direct-unsafe",
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "verified run {run_idx} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let line = String::from_utf8_lossy(&out.stdout)
                .lines()
                .find(|l| l.trim_start().starts_with('{'))
                .unwrap()
                .to_owned();
            let rec: Value = serde_json::from_str(&line).unwrap();
            cached_counts.push(rec["modules_cached"].as_u64().unwrap());
        }
        assert_eq!(srv_b.join().unwrap().len(), 2);
        assert_eq!(cached_counts, vec![0, 3]);
    }
}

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
