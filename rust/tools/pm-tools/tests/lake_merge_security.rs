//! End-to-end OS-process integration tests for `pm-lake-merge`:
//! - P1: Synthetic harmless probe verifying Lean child processes cannot read
//!   credentials (`PM_MULTI_MERGE_TOKEN` / `PM_MULTI_MERGE_RECEIPT_KEY`),
//!   enforce `PR_SET_NO_NEW_PRIVS` + `RLIMIT_CORE=0`, and separate
//!   credential-free `verify` from trusted `sign`.
//! - P2: Real loopback HTTP `run-once` proving a bad first task failing
//!   assembly/guard never blocks the second task from compiling and settling.

#![cfg(unix)]

use pm_domain::{
    MultiMergeExportFrame, MultiMergeExportHeader, MultiMergeExportNode, MultiMergePendingTask,
    MultiMergeSettleResponse, SignedMultiMergeReceipt,
};
use pm_service::verifier::verify_multi_merge_receipt;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

const SYNTHETIC_TOKEN: &str = "SYNTHETIC_TEST_TOKEN_DO_NOT_USE_0123456789abcdef";
const SYNTHETIC_KEY: &str = "SYNTHETIC_TEST_RECEIPT_KEY_DO_NOT_USE_fedcba9876";

fn write_probe_lean_script(path: &Path) {
    // Harmless synthetic probe masquerading as `lean`:
    // 1) Fails loudly if any credential env var leaked to the child process.
    // 2) Verifies Linux NoNewPrivs=1 and RLIMIT_CORE=0.
    // 3) Creates the requested `-o <olean>` file and emits the Audit marker on Audit.lean.
    let script = r#"#!/bin/sh
set -eu
if [ -n "${PM_MULTI_MERGE_TOKEN:-}" ] || [ -n "${PM_MULTI_MERGE_RECEIPT_KEY:-}" ]; then
  echo "CREDENTIAL_ENV_LEAKED" >&2
  exit 91
fi
if [ -r /proc/self/status ]; then
  if ! grep -q '^NoNewPrivs:[[:space:]]*1$' /proc/self/status; then
    echo "NO_NEW_PRIVS_NOT_SET" >&2
    exit 92
  fi
fi
if [ "$(ulimit -c)" != "0" ]; then
  echo "RLIMIT_CORE_NOT_ZERO" >&2
  exit 93
fi
out=""
src=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o)
      out="$2"
      shift 2
      ;;
    -M|-j|-R)
      shift 2
      ;;
    -*)
      shift 1
      ;;
    *)
      src="$1"
      shift 1
      ;;
  esac
done
if [ -n "$out" ]; then
  mkdir -p "$(dirname "$out")"
  printf 'synthetic-olean\n' > "$out"
fi
case "$src" in
  */Audit.lean)
    echo 'PM_MULTI_MERGE_AUDIT_OK {"target":"demo_root","axioms":["propext"]}'
    ;;
esac
"#;
    fs::write(path, script).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn sample_ndjson(task_id: &str, helpers: &str) -> String {
    let header = MultiMergeExportFrame::Header(MultiMergeExportHeader {
        format_version: 1,
        task_id: task_id.into(),
        merge_version: 1,
        module_name: "Demo.Probe".into(),
        frozen_statement: "theorem demo_root : True".into(),
        imports: vec!["Init".into()],
        allowed_imports: vec!["Init".into()],
        shared_prelude: String::new(),
    });
    let node = MultiMergeExportFrame::Node(MultiMergeExportNode {
        id: "root".into(),
        seq: 1,
        root: true,
        statement: "theorem demo_root : True".into(),
        imports: vec!["Init".into()],
        deps: vec![],
        children: vec![],
        body: Some("by trivial".into()),
        helpers: helpers.into(),
        decomposed: false,
    });
    format!(
        "{}\n{}\n",
        serde_json::to_string(&header).unwrap(),
        serde_json::to_string(&node).unwrap()
    )
}

#[test]
fn verify_is_credential_free_blocks_env_leakage_and_separates_signing() {
    let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
    let tmp = tempfile::tempdir().unwrap();
    let ndjson = tmp.path().join("task.ndjson");
    let project_dir = tmp.path().join("project");
    let build_dir = tmp.path().join("build");
    let outcome_path = tmp.path().join("outcome.json");
    let receipt_path = tmp.path().join("receipt.json");
    let key_file = tmp.path().join("synthetic.key");
    let probe_lean = tmp.path().join("probe-lean.sh");

    fs::write(
        &ndjson,
        sample_ndjson("L-probe", "private lemma h_priv : True := trivial"),
    )
    .unwrap();
    fs::write(&key_file, format!("{SYNTHETIC_KEY}\n")).unwrap();
    write_probe_lean_script(&probe_lean);

    // 1. Export offline project.
    let exp = Command::new(bin)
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
        exp.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&exp.stderr)
    );

    // 1b. Verify `ProofMeshTask/Contract.lean` is emitted and scheduled in
    //     `dag.json` in total isolation from all `Node_n*` modules, while
    //     both `Root` and `Audit` depend on `Contract`.
    let contract_src = fs::read_to_string(project_dir.join("ProofMeshTask/Contract.lean")).unwrap();
    assert!(contract_src.contains("abbrev proofMeshFrozenContract : Prop :="));
    assert!(!contract_src.contains("Node_n"));
    let dag: serde_json::Value =
        serde_json::from_slice(&fs::read(project_dir.join("dag.json")).unwrap()).unwrap();
    let dag_mods = dag["modules"].as_array().unwrap();
    let find_deps = |name: &str| -> Vec<String> {
        dag_mods
            .iter()
            .find(|m| m["module_name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("missing {name} in dag.json"))["deps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let contract_deps = find_deps("ProofMeshTask.Contract");
    assert!(
        !contract_deps.iter().any(|d| d.contains("Node_n")),
        "Contract.lean must NEVER depend on untrusted Node_n* modules: {contract_deps:?}"
    );
    assert!(
        find_deps("ProofMeshTask.Root").contains(&"ProofMeshTask.Contract".to_owned()),
        "Root.lean must depend on ProofMeshTask.Contract"
    );
    assert!(
        find_deps("ProofMeshTask.Audit").contains(&"ProofMeshTask.Contract".to_owned()),
        "Audit.lean must depend on ProofMeshTask.Contract"
    );

    // 2. `verify` MUST reject signing flags (strictly credential-free).
    let reject_sign = Command::new(bin)
        .args([
            "verify",
            "--project-dir",
            project_dir.to_str().unwrap(),
            "--lean-bin",
            probe_lean.to_str().unwrap(),
            "--lean-path",
            "/nonexistent",
            "--sandbox",
            "direct-unsafe",
            "--sign-receipt-out",
            receipt_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!reject_sign.status.success());
    assert!(String::from_utf8_lossy(&reject_sign.stderr).contains("credential-free"));

    // 3. `verify` with synthetic env secrets present still strips them from the
    //    child probe process and sets NoNewPrivs + RLIMIT_CORE=0.
    let ver = Command::new(bin)
        .env("PM_MULTI_MERGE_TOKEN", SYNTHETIC_TOKEN)
        .env("PM_MULTI_MERGE_RECEIPT_KEY", SYNTHETIC_KEY)
        .args([
            "verify",
            "--project-dir",
            project_dir.to_str().unwrap(),
            "--build-dir",
            build_dir.to_str().unwrap(),
            "--lean-bin",
            probe_lean.to_str().unwrap(),
            "--lean-path",
            "/synthetic/mathlib",
            "--sandbox",
            "direct-unsafe",
            "--worker-id",
            "synthetic-probe-01",
            "--outcome-out",
            outcome_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        ver.status.success(),
        "verify probe failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ver.stdout),
        String::from_utf8_lossy(&ver.stderr)
    );

    // 4. Separate `sign` process signs the outcome file without invoking Lean.
    let signed_cmd = Command::new(bin)
        .args([
            "sign",
            "--outcome",
            outcome_path.to_str().unwrap(),
            "--receipt-key-file",
            key_file.to_str().unwrap(),
            "--out",
            receipt_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        signed_cmd.status.success(),
        "sign failed: {}",
        String::from_utf8_lossy(&signed_cmd.stderr)
    );
    let signed: SignedMultiMergeReceipt =
        serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    let verified = verify_multi_merge_receipt(&signed, SYNTHETIC_KEY, &[]).unwrap();
    assert_eq!(verified.task_id, "L-probe");
    assert_eq!(verified.outcome, "passed");
    assert_eq!(verified.axioms, vec!["propext".to_owned()]);
}

#[test]
fn run_once_isolates_bad_first_task_and_settles_second_task_over_http() {
    let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
    let tmp = tempfile::tempdir().unwrap();
    let work_dir = tmp.path().join("work");
    let token_file = tmp.path().join("synthetic.token");
    let key_file = tmp.path().join("synthetic.key");
    let probe_lean = tmp.path().join("probe-lean.sh");

    fs::write(&token_file, format!("{SYNTHETIC_TOKEN}\n")).unwrap();
    fs::write(&key_file, format!("{SYNTHETIC_KEY}\n")).unwrap();
    write_probe_lean_script(&probe_lean);

    let pending = vec![
        MultiMergePendingTask {
            task_id: "L-bad-first".into(),
            module_name: "Demo.Probe".into(),
            merge_version: 1,
            status: "ACTIVE".into(),
            node_count: 1,
            estimated_bytes: 256,
        },
        MultiMergePendingTask {
            task_id: "L-good-second".into(),
            module_name: "Demo.Probe".into(),
            merge_version: 1,
            status: "ACTIVE".into(),
            node_count: 1,
            estimated_bytes: 256,
        },
    ];
    let mut exports = BTreeMap::new();
    // First task fails guard during assembly (`run_elab`).
    exports.insert(
        "L-bad-first".to_owned(),
        sample_ndjson("L-bad-first", "run_elab pure ()"),
    );
    // Second task is valid (with legacy `private` helper).
    exports.insert(
        "L-good-second".to_owned(),
        sample_ndjson("L-good-second", "private lemma helper_ok : True := trivial"),
    );

    let settled_receipts: Arc<Mutex<Vec<(String, SignedMultiMergeReceipt)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let settled_srv = Arc::clone(&settled_receipts);
    let server = thread::spawn(move || {
        // Expect 4 requests: GET /tasks, GET L-bad-first/export, GET L-good-second/export, POST L-good-second/settle.
        for _ in 0..4 {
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
            let mut auth_ok = false;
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
                    } else if k.eq_ignore_ascii_case("authorization") {
                        auth_ok = v.trim() == format!("Bearer {SYNTHETIC_TOKEN}");
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body).unwrap();
            }

            if !auth_ok {
                let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
                continue;
            }

            let (status, ctype, resp_body) = match (method, path) {
                ("GET", "/internal/multi-merge/tasks") => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({ "tasks": pending }).to_string(),
                ),
                ("GET", p) if p.starts_with("/internal/multi-merge/tasks/L-bad-first/export") => (
                    "200 OK",
                    "application/x-ndjson",
                    exports["L-bad-first"].clone(),
                ),
                ("GET", p) if p.starts_with("/internal/multi-merge/tasks/L-good-second/export") => {
                    (
                        "200 OK",
                        "application/x-ndjson",
                        exports["L-good-second"].clone(),
                    )
                }
                ("POST", "/internal/multi-merge/tasks/L-good-second/settle") => {
                    let signed: SignedMultiMergeReceipt = serde_json::from_slice(&body).unwrap();
                    let payload = verify_multi_merge_receipt(&signed, SYNTHETIC_KEY, &[]).unwrap();
                    settled_srv
                        .lock()
                        .unwrap()
                        .push(("L-good-second".into(), signed));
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
    });

    let run = Command::new(bin)
        .args([
            "run-once",
            "--host-url",
            &format!("http://{addr}"),
            "--work-dir",
            work_dir.to_str().unwrap(),
            "--token-file",
            token_file.to_str().unwrap(),
            "--receipt-key-file",
            key_file.to_str().unwrap(),
            "--lean-bin",
            probe_lean.to_str().unwrap(),
            "--lean-path",
            "/synthetic/mathlib",
            "--sandbox",
            "direct-unsafe",
            "--worker-id",
            "synthetic-http-01",
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        run.status.success(),
        "run-once failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let settled = settled_receipts.lock().unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].0, "L-good-second");
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(stdout.contains("deterministic_export_error"), "{stdout}");
    assert!(stdout.contains("L-bad-first"), "{stdout}");
    assert!(stdout.contains("L-good-second"), "{stdout}");
}

/// Regression test exercising the DEFAULT `--sandbox bwrap` path (no
/// `--sandbox direct-unsafe`):
/// - Startup probe succeeds (verifying isolation flags & secret file masks).
/// - Runtime module compile hits a `bwrap:` bind/mount failure (exit 1).
/// - Verifies `pm-lake-merge` classifies it as `infra_fault/environment`
///   (NEVER `failed/proof_rejected`) so the task remains `ACTIVE` and is NEVER
///   terminated into `MERGE_FAILED`.
#[cfg(target_os = "linux")]
#[test]
fn default_bwrap_runtime_failure_after_probe_classifies_infra_fault_and_keeps_task_active() {
    let bin = env!("CARGO_BIN_EXE_pm-lake-merge");
    let tmp = tempfile::tempdir().unwrap();
    let work_dir = tmp.path().join("work");
    let token_file = tmp.path().join("synthetic.token");
    let key_file = tmp.path().join("synthetic.key");
    let fake_bwrap = tmp.path().join("fake-bwrap.sh");
    let fake_lean = tmp.path().join("fake-lean.sh");

    fs::write(&token_file, format!("{SYNTHETIC_TOKEN}\n")).unwrap();
    fs::write(&key_file, format!("{SYNTHETIC_KEY}\n")).unwrap();
    fs::write(&fake_lean, "#!/bin/sh\necho 'Lean (version 4.36.0)'\n").unwrap();
    let mut lean_perms = fs::metadata(&fake_lean).unwrap().permissions();
    lean_perms.set_mode(0o755);
    fs::set_permissions(&fake_lean, lean_perms).unwrap();

    // Controllable mock `bwrap`:
    // 1. Confirms no credential env leaked and all mandatory bwrap isolation flags
    //    plus `/dev/null` secret-file masks were passed.
    // 2. Succeeds on the startup `--version` probe (exit 0).
    // 3. Fails on actual module compilation (`-o ...`) with a realistic bwrap error (exit 1).
    let bwrap_script = r#"#!/bin/sh
set -eu
if [ -n "${PM_MULTI_MERGE_TOKEN:-}" ] || [ -n "${PM_MULTI_MERGE_RECEIPT_KEY:-}" ]; then
  echo "CREDENTIAL_ENV_LEAKED_TO_BWRAP" >&2
  exit 91
fi
args="$*"
for req in --unshare-user --unshare-net --unshare-pid --unshare-ipc --unshare-uts --die-with-parent --clearenv --cap-drop; do
  case "$args" in
    *"$req"*) ;;
    *) echo "MISSING_BWRAP_FLAG:$req" >&2; exit 92 ;;
  esac
done
case "$args" in
  *"/dev/null"*"synthetic.key"*) ;;
  *) echo "MISSING_SECRET_FILE_MASK" >&2; exit 93 ;;
esac
case "$args" in
  *"--version"*)
    echo "Lean (version 4.36.0)"
    exit 0
    ;;
  *)
    echo "bwrap: Can't bind /work/build: Permission denied" >&2
    exit 1
    ;;
esac
"#;
    fs::write(&fake_bwrap, bwrap_script).unwrap();
    let mut bw_perms = fs::metadata(&fake_bwrap).unwrap().permissions();
    bw_perms.set_mode(0o755);
    fs::set_permissions(&fake_bwrap, bw_perms).unwrap();

    let pending = vec![MultiMergePendingTask {
        task_id: "L-bwrap-fail".into(),
        module_name: "Demo.Probe".into(),
        merge_version: 1,
        status: "ACTIVE".into(),
        node_count: 1,
        estimated_bytes: 256,
    }];
    let ndjson = sample_ndjson("L-bwrap-fail", "");
    let received_payloads: Arc<Mutex<Vec<pm_domain::MultiMergeReceiptPayload>>> =
        Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let payloads_srv = Arc::clone(&received_payloads);
    let server = thread::spawn(move || {
        // Expect 3 requests: GET /tasks, GET /export, POST /settle.
        for _ in 0..3 {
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
                ("GET", p) if p.starts_with("/internal/multi-merge/tasks/L-bwrap-fail/export") => {
                    ("200 OK", "application/x-ndjson", ndjson.clone())
                }
                ("POST", "/internal/multi-merge/tasks/L-bwrap-fail/settle") => {
                    let signed: SignedMultiMergeReceipt = serde_json::from_slice(&body).unwrap();
                    let payload = verify_multi_merge_receipt(&signed, SYNTHETIC_KEY, &[]).unwrap();
                    let manifest_sha = payload.manifest_sha256.clone();
                    let merge_ver = payload.merge_version;
                    let is_infra = payload.outcome == "infra_fault";
                    payloads_srv.lock().unwrap().push(payload);
                    (
                        "200 OK",
                        "application/json",
                        serde_json::to_string(&MultiMergeSettleResponse {
                            ok: true,
                            applied: !is_infra,
                            task_id: "L-bwrap-fail".into(),
                            merge_version: merge_ver,
                            status: if is_infra {
                                "ACTIVE".into()
                            } else {
                                "MERGE_FAILED".into()
                            },
                            manifest_sha256: manifest_sha,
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
    });

    // Note: NO `--sandbox direct-unsafe`! Uses default Linux `--sandbox bwrap`.
    let run = Command::new(bin)
        .args([
            "run-once",
            "--host-url",
            &format!("http://{addr}"),
            "--work-dir",
            work_dir.to_str().unwrap(),
            "--token-file",
            token_file.to_str().unwrap(),
            "--receipt-key-file",
            key_file.to_str().unwrap(),
            "--bwrap-bin",
            fake_bwrap.to_str().unwrap(),
            "--lean-bin",
            fake_lean.to_str().unwrap(),
            "--lean-path",
            "/synthetic/mathlib",
            "--worker-id",
            "synthetic-bwrap-01",
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        run.status.success(),
        "run-once with default bwrap failed unexpectedly: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let payloads = received_payloads.lock().unwrap();
    assert_eq!(payloads.len(), 1);
    assert_eq!(
        payloads[0].outcome, "infra_fault",
        "sandbox failure MUST NOT classify as failed/proof_rejected: {:?}",
        payloads[0]
    );
    assert_eq!(
        payloads[0].failure_class.as_deref(),
        Some("environment"),
        "expected failure_class=environment: {:?}",
        payloads[0]
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(stdout.contains("\"stage\":\"infra_fault\""), "{stdout}");
}
