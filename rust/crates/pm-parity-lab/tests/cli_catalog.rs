//! CLI integration regressions for catalog round-trips, CWD-independent
//! signatures, and mixed legacy/corrupt batch inputs (#727 review round 2).

use pm_parity_lab::json::Json;
use pm_parity_lab::sha256::{normalize_crlf, sha256_hex};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or_default();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "pm-parity-lab-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repository root")
}

fn run_cli(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_pm-parity-lab"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run pm-parity-lab")
}

fn parse_json(path: &Path) -> Json {
    Json::parse(&fs::read_to_string(path).expect("read json")).expect("parse json")
}

fn find_entry<'a>(catalog: &'a Json, kind: &str) -> &'a Json {
    catalog
        .get("entries")
        .and_then(Json::as_array)
        .expect("entries")
        .iter()
        .find(|entry| entry.get("kind").and_then(Json::as_str) == Some(kind))
        .expect("catalog kind")
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn catalog_for(cwd: &Path, candidate: &str, out_dir: &Path, stem: &str) -> (Json, String) {
    let catalog_path = out_dir.join(format!("{stem}.catalog.json"));
    let revision = "a".repeat(40);
    let output = run_cli(
        cwd,
        &[
            candidate,
            "--catalog-out",
            catalog_path.to_str().unwrap(),
            "--revision",
            &revision,
            "--lean-toolchain",
            "leanprover/lean4:v4.36.0",
            "--timeout-secs",
            "120",
        ],
    );
    assert!(
        output.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rendered = fs::read_to_string(&catalog_path).unwrap();
    (Json::parse(&rendered).expect("catalog json"), rendered)
}

#[test]
fn catalog_export_is_cwd_independent_and_input_sensitive() {
    let root = repo_root();
    let temp = TempDir::new("catalog");
    let fixture_rel = "rust/crates/pm-parity-lab/tests/fixtures/reflection_small.v02.json";
    let fixture = root.join(fixture_rel);

    let (catalog_root, rendered_root) = catalog_for(&root, fixture_rel, temp.path(), "root");
    let rust_cwd = root.join("rust");
    let (catalog_rust, rendered_rust) = catalog_for(
        &rust_cwd,
        "crates/pm-parity-lab/tests/fixtures/reflection_small.v02.json",
        temp.path(),
        "rust",
    );
    assert_eq!(catalog_root, catalog_rust);
    assert_eq!(
        Json::parse(&rendered_root).unwrap(),
        Json::parse(&rendered_rust).unwrap()
    );
    let temp_marker = temp.path().to_string_lossy().into_owned();
    assert!(!rendered_root.contains(&temp_marker));
    assert!(!rendered_root.contains("crates\\pm-parity-lab"));

    let research = find_entry(&catalog_root, "research");
    assert_eq!(
        research.get("probe_type").and_then(Json::as_str),
        Some("reflection_mobius")
    );
    assert_eq!(
        research.get("target_node").and_then(Json::as_str),
        Some("short2_simultaneous_peaks")
    );
    assert_eq!(
        research.get("rough_control_verdict").and_then(Json::as_str),
        Some("negative_finding")
    );
    assert!(research.get("source_sha256").is_none());
    assert!(research.get("reuse_mode").is_none());
    assert!(research.get("import").is_none());
    let config_digest = research
        .get("config_sha256")
        .and_then(Json::as_str)
        .expect("config digest");
    let expected_config = sha256_hex(&normalize_crlf(&fs::read(&fixture).unwrap()));
    assert_eq!(config_digest, expected_config);
    assert!(research
        .get("report_sha256")
        .and_then(Json::as_str)
        .is_some_and(is_sha256));

    let kit = find_entry(&catalog_root, "kit");
    let expected_signature =
        fs::read_to_string(root.join("docs/research/short2_finite_variance_transfer.signature"))
            .unwrap();
    assert_eq!(
        kit.get("checked_signature").and_then(Json::as_str),
        Some(expected_signature.trim())
    );

    let modified = TempDir::new("modified");
    let modified_path = modified.path().join("modified.json");
    let mut text = fs::read_to_string(&fixture).unwrap();
    assert!(text.contains("1006"));
    text = text.replace("1006", "1008");
    fs::write(&modified_path, text).unwrap();
    let (catalog_modified, _) = catalog_for(
        &root,
        modified_path.to_str().unwrap(),
        temp.path(),
        "modified",
    );
    let modified_research = find_entry(&catalog_modified, "research");
    assert_ne!(
        modified_research
            .get("config_sha256")
            .and_then(Json::as_str),
        Some(config_digest)
    );
    assert_ne!(
        modified_research
            .get("report_sha256")
            .and_then(Json::as_str),
        research.get("report_sha256").and_then(Json::as_str)
    );
    assert_eq!(
        find_entry(&catalog_modified, "kit")
            .get("checked_signature")
            .and_then(Json::as_str),
        Some(expected_signature.trim())
    );
}

#[test]
fn mixed_batch_reports_legacy_skip_corrupt_error_and_valid_success() {
    let root = repo_root();
    let temp = TempDir::new("batch");
    let batch_dir = temp.path().join("batch");
    let out_dir = temp.path().join("out");
    fs::create_dir_all(&batch_dir).unwrap();
    fs::copy(
        root.join("rust/crates/pm-parity-lab/tests/fixtures/reflection_small.v02.json"),
        batch_dir.join("new.json"),
    )
    .unwrap();
    fs::copy(
        root.join("docs/research/prime_liouville_shift.json"),
        batch_dir.join("legacy.json"),
    )
    .unwrap();
    fs::write(batch_dir.join("broken.json"), "{ not valid json").unwrap();
    let catalog_path = temp.path().join("batch.catalog.json");
    let revision = "b".repeat(40);
    let output = run_cli(
        &root,
        &[
            "--batch-dir",
            batch_dir.to_str().unwrap(),
            "--out-dir",
            out_dir.to_str().unwrap(),
            "--catalog-out",
            catalog_path.to_str().unwrap(),
            "--revision",
            &revision,
            "--lean-toolchain",
            "leanprover/lean4:v4.36.0",
            "--timeout-secs",
            "120",
        ],
    );
    assert!(
        output.status.success(),
        "batch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let index = parse_json(&out_dir.join("index.json"));
    let rows = index.as_array().expect("index array");
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().any(|row| {
        row.get("id").and_then(Json::as_str) == Some("goldbach-reflection-mobius-small")
            && row.get("probe_type").and_then(Json::as_str) == Some("reflection_mobius")
            && row
                .get("config_sha256")
                .and_then(Json::as_str)
                .is_some_and(is_sha256)
    }));
    assert!(rows.iter().any(|row| {
        row.get("file").and_then(Json::as_str) == Some("legacy.json")
            && row.get("skipped").and_then(Json::as_bool) == Some(true)
            && row.get("schema_version").and_then(Json::as_i64) == Some(1)
            && row.get("reason").and_then(Json::as_str) == Some("legacy_schema_version_1")
    }));
    assert!(rows.iter().any(|row| {
        row.get("file").and_then(Json::as_str) == Some("broken.json")
            && row
                .get("error")
                .and_then(Json::as_str)
                .is_some_and(|error| !error.is_empty())
    }));

    let catalog = parse_json(&catalog_path);
    let entries = catalog.get("entries").and_then(Json::as_array).unwrap();
    assert_eq!(entries.len(), 2);
    let research = find_entry(&catalog, "research");
    assert!(research.get("reuse_mode").is_none());
    assert!(research.get("source_sha256").is_none());
}
