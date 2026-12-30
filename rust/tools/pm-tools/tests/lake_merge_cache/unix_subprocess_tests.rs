mod mock_host;

use super::project::{export_project, sample_baseline_ndjson};
use mock_host::serve_two_cycles;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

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
