#![cfg(target_os = "linux")]
use pm_executor::{run_trusted_probe, LeanProbe, Limits, ProbeOutcome};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
    time::Duration,
};

#[test]
#[ignore = "requires PM_EXECUTOR_LEAN_BIN with a real matching lean and lake, plus Python"]
fn compare_legacy_verifier_with_the_same_lean_toolchain() {
    let bin = PathBuf::from(env::var_os("PM_EXECUTOR_LEAN_BIN").expect("set PM_EXECUTOR_LEAN_BIN"));
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("lakefile.toml"),
        "name = 'fixture'\nversion = '0.0.1'\n",
    )
    .unwrap();
    let tool = bin.join("lean");
    let limits = Limits {
        timeout: Duration::from_secs(20),
        output_bytes: 65536,
        address_space_bytes: 8 << 30,
    };
    let cases = [
        (
            "theorem goal : True := by trivial",
            "theorem goal : True",
            "checked",
        ),
        (
            "theorem goal : False := by trivial",
            "theorem goal : False",
            "LEAN_DIAG",
        ),
        (
            "theorem goal : True := by exact unknownToken",
            "theorem goal : True",
            "LEAN_DIAG",
        ),
        (
            "theorem goal : True := by exact (",
            "theorem goal : True",
            "LEAN_DIAG",
        ),
        (
            "theorem goal : True := by sorry",
            "theorem goal : True",
            "LEAN_DIAG",
        ),
    ];
    for (source, signature, expected) in cases {
        let old = Command::new(env::var_os("PM_EXECUTOR_PYTHON").unwrap_or_else(|| "python3".into()))
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .args(["-c", r#"import sys
from proofmesh.verifier import Verifier
v = Verifier('lean', lean_bin=sys.argv[1], project_dir=sys.argv[2], l1_sandbox='none', unsafe_host_l1=True)
r = v.verify(sys.argv[3], sys.argv[4], allowed_imports=())
print('checked' if r.ok and r.compiler_checked else r.execution_class)"#])
            .arg(&bin).arg(project.path()).args([source,signature]).output().unwrap();
        assert!(
            old.status.success(),
            "{}",
            String::from_utf8_lossy(&old.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&old.stdout).trim(), expected);
        let outcome = run_trusted_probe(
            &LeanProbe {
                lean: &tool,
                directory: project.path(),
                source,
                declaration: "goal",
                memory_mb: 512,
                threads: 1,
            },
            limits,
            &AtomicBool::new(false),
        );
        let class = match &outcome {
            ProbeOutcome::Checked => "checked",
            ProbeOutcome::Failed { class, .. } => class.as_str(),
        };
        assert_eq!(class, expected, "{outcome:?}");
    }
}
