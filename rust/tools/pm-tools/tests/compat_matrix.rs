//! Exercise the actual gate in an empty checkout without a Python builder.
use serde_json::json;
use std::{fs, process::Command};

#[test]
fn native_worker_and_missing_compatibility_field() {
    let root = tempfile::tempdir().unwrap();
    let docs = root.path().join("docs");
    let package = root.path().join("proofmesh");
    fs::create_dir(&docs).unwrap();
    fs::create_dir(&package).unwrap();
    fs::write(package.join("__init__.py"), "__version__ = \"1.0\"\n").unwrap();
    fs::write(package.join("worker.py"), "from . import worker_version\n").unwrap();
    fs::write(
        package.join("worker_version.py"),
        "WORKER_VERSION = \"1.0\"\nWORKER_PROTOCOL = 1\n",
    )
    .unwrap();
    let mut row = json!({"id":"fixture","engine":"dev","web_ref":"main","client_ref":"main","worker_ref":"main","worker_build":true});
    let run = |row: &serde_json::Value| {
        fs::write(
            docs.join("compat-manifest.json"),
            json!({"schema":1,"combinations":[row]}).to_string(),
        )
        .unwrap();
        Command::new(env!("CARGO_BIN_EXE_check-compat-matrix"))
            .current_dir(root.path())
            .env("PROOFMESH_TEST_PYTHON", root.path().join("missing-python"))
            .env_remove("COMPAT_WEB_ARTIFACT")
            .env_remove("COMPAT_WEB_BASE_URL")
            .env_remove("COMPAT_CLIENT_ARTIFACT")
            .output()
            .unwrap()
    };
    let good = run(&row);
    let report = String::from_utf8(good.stdout).unwrap();
    assert!(good.status.success(), "{report}");
    let cells: Vec<_> = report
        .lines()
        .nth(1)
        .unwrap()
        .split_whitespace()
        .take(5)
        .collect();
    assert_eq!(
        cells,
        ["fixture", "skipped", "skipped", "skipped", "measured"]
    );
    fs::write(package.join("db.py"), "").unwrap();
    fs::write(package.join("worker.py"), "from . import db\n").unwrap();
    let broken = run(&row);
    assert_eq!(broken.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&broken.stdout).contains("worker build failed"));
    row.as_object_mut().unwrap().remove("worker_ref");
    let missing = run(&row);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("missing required field worker_ref"));
}
