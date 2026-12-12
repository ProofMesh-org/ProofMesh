//! Replaces the historical worker bundle's repository-wide image command test.
use std::{path::Path, process::Command};

#[test]
fn verifier_recipe_cli() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let fixture = tempfile::tempdir().unwrap();
    let recipe = root.join("deploy/Dockerfile.verifier");
    let broken = fixture.path().join("Dockerfile");
    std::fs::write(
        &broken,
        std::fs::read_to_string(&recipe)
            .unwrap()
            .replace("sha256sum -c", "echo"),
    )
    .unwrap();
    for (path, status) in [(&recipe, 0), (&broken, 1)] {
        let output = Command::new(env!("CARGO_BIN_EXE_check-verifier-image"))
            .arg(path)
            .arg("--json")
            .current_dir(&root)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(status));
        assert!(output.stderr.is_empty());
        let data: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["ok"], status == 0);
        assert_eq!(data["checks"].as_array().unwrap().len(), 10);
    }
}
