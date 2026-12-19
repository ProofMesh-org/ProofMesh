//! Pure-Rust tests for toolkit snapshot generation, atomic publishing, Host validation,
//! route hints, and Tool-Maker extraction drafts (#674 / #684).

use pm_service::mcp::toolkit::ToolkitCatalog;
use pm_service::mcp::toolkit_ops::{
    barrier_entry, build_snapshot, committed_files, extraction_draft, publish_snapshot, route_hints,
};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let mut nonce = [0u8; 8];
        let _ = getrandom::getrandom(&mut nonce);
        let dir = std::env::temp_dir().join(format!(
            "pm_{prefix}_{}_{}",
            std::process::id(),
            hex::encode(nonce)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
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

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "ProofMesh Test")
        .env("GIT_AUTHOR_EMAIL", "test@proofmesh.invalid")
        .env("GIT_COMMITTER_NAME", "ProofMesh Test")
        .env("GIT_COMMITTER_EMAIL", "test@proofmesh.invalid")
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn seed_toolkit_repo(root: &Path) -> String {
    git(root, &["init", "-q"]);
    write_file(root, "lean-toolchain", "leanprover/lean4:v4.36.0\n");
    write_file(
        root,
        "lake-manifest.json",
        &json!({
            "packages": [{ "name": "mathlib", "rev": "1111111111111111111111111111111111111111" }]
        })
        .to_string(),
    );
    write_file(
        root,
        "docs/tool_catalog.json",
        &json!({
            "schema_version": 1,
            "entries": [
                {
                    "id": "doc-no-path",
                    "kind": "document",
                    "stage": "reference",
                    "summary": "Document entry without optional path."
                },
                {
                    "id": "kloosterman-kit",
                    "kind": "lean_module",
                    "stage": "verified",
                    "summary": "Kloosterman Weil bound helpers.",
                    "import": "GoldbachCircleToolkit.KloostermanKit",
                    "symbols": ["kloosterman_weil", "kloosterman_weil"]
                }
            ]
        })
        .to_string(),
    );
    write_file(
        root,
        "docs/route_barriers_2026.json",
        &json!({
            "schema_version": 1,
            "entries": [{
                "id": "B09-grh-pointwise-single-log-gap",
                "category": "parity",
                "status": "OPEN",
                "title": "Single-log parity gap",
                "summary": "GRH alone does not beat single-log pointwise parity.",
                "toolkit_symbols": ["kloosterman_weil"]
            }]
        })
        .to_string(),
    );
    write_file(
        root,
        "docs/route_barriers.d/ext.json",
        &json!({
            "schema_version": 1,
            "kind": "external-route-ledger",
            "source": { "id": "ext-2026" },
            "entries": [{
                "id": "EXT-null-tags",
                "status": "OPEN",
                "title": "External null-tags test",
                "claim": "External claim with nullable tags and terms.",
                "tags": null,
                "terms": null
            }]
        })
        .to_string(),
    );
    write_file(
        root,
        "docs/literature/index.d/paper.json",
        &json!({
            "schema_version": 1,
            "id": "paper-2026-kloosterman",
            "title": "Kloosterman Note",
            "track": "sieve",
            "year": 2026,
            "one_line_takeaway": "Shows how Kloosterman sums interact with B09.",
            "digest_path": "docs/literature/kloosterman.md",
            "audit": {
                "status": "VERIFIED",
                "provenance_tier": "PEER_REVIEWED",
                "unrefereed": false
            },
            "taxonomy": {
                "domains": ["analytic-nt"],
                "related_barriers": ["B09-grh-pointwise-single-log-gap"],
                "related_toolkit_modules": ["GoldbachCircleToolkit.KloostermanKit"]
            }
        })
        .to_string(),
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "seed toolkit"]);
    git(root, &["rev-parse", "HEAD"])
}

#[test]
fn toolkit_catalog_accepts_256_symbols_and_rejects_257() {
    let make = |n: usize| {
        let symbols: Vec<String> = (0..n).map(|i| format!("sym_{i}")).collect();
        json!({
            "schema_version": 1,
            "revision": "0123456789abcdef0123456789abcdef01234567",
            "source_repo": "https://github.com/ProofMesh-org/ProofMesh",
            "lean_toolchain": "leanprover/lean4:v4.36.0",
            "mathlib_rev": null,
            "entries": [{
                "id": "large-kit",
                "kind": "kit",
                "stage": "verified",
                "summary": "Kit exporting many symbols.",
                "symbols": symbols
            }]
        })
        .to_string()
    };
    assert!(ToolkitCatalog::from_json_str(&make(256)).is_ok());
    assert!(ToolkitCatalog::from_json_str(&make(257)).is_err());
}

#[test]
fn build_publish_and_route_hints_from_committed_git_objects() {
    let tmp = TempDir::new("toolkit_snap");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let rev = seed_toolkit_repo(&repo);
    let source_repo = "https://github.com/Crescent12138/goldbach-grh-circle-toolkit";

    // Dirty working-tree mutation must be ignored because build_snapshot reads committed Git objects only.
    write_file(&repo, "docs/tool_catalog.json", "{ broken json");

    let snap = build_snapshot(&repo, &rev, source_repo, true).expect("valid snapshot");
    let out_file = tmp.path().join("out/toolkit-catalog.json");
    publish_snapshot(&snap, &out_file).expect("atomic publish");
    let published = fs::read_to_string(&out_file).unwrap();
    assert!(ToolkitCatalog::from_json_str(&published).is_ok());

    let hints = route_hints(&snap, "B09-grh-pointwise-single-log-gap").expect("route hints");
    assert_eq!(hints["kit_ids"], json!(["kloosterman-kit"]));
    assert_eq!(hints["literature"][0]["id"], "paper-2026-kloosterman");

    // Reject invalid source_repo upfront (http:// and embedded credentials).
    assert!(build_snapshot(&repo, &rev, "http://github.com/org/repo", true).is_err());
    assert!(build_snapshot(&repo, &rev, "https://user:pass@github.com/org/repo", true).is_err());
}

#[test]
fn committed_files_handles_three_thousand_shards_without_pipe_deadlock() {
    let tmp = TempDir::new("toolkit_many");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let _rev1 = seed_toolkit_repo(&repo);
    for i in 0..3_000 {
        let shard = json!({
            "id": format!("shard-kit-{i:04}"),
            "kind": "document",
            "stage": "reference",
            "summary": format!("Shard {i:04} exercises concurrent git cat-file batch I/O.")
        });
        write_file(
            &repo,
            &format!("docs/catalog.d/shard_{i:04}.json"),
            &shard.to_string(),
        );
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "add 3000 toolkit shards"]);
    let rev = git(&repo, &["rev-parse", "HEAD"]);

    let (tx, rx) = std::sync::mpsc::channel();
    let root = repo.clone();
    let revision = rev.clone();
    let worker = std::thread::spawn(move || {
        let _ = tx.send(committed_files(&root, &revision, true));
    });
    let files = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("committed_files timed out (git cat-file --batch pipe deadlock?)")
        .expect("valid multi-shard files");
    worker.join().expect("snapshot worker thread");
    assert_eq!(files.len(), 3_006);
    assert!(files["docs/catalog.d/shard_2999.json"].contains("Shard 2999"));
}

#[test]
fn publish_snapshot_atomically_replaces_existing_snapshot() {
    let tmp = TempDir::new("toolkit_publish");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let rev = seed_toolkit_repo(&repo);
    let source_repo = "https://github.com/Crescent12138/goldbach-grh-circle-toolkit";
    let first = build_snapshot(&repo, &rev, source_repo, true).expect("first snapshot");
    let out_file = tmp.path().join("out/toolkit-catalog.json");
    publish_snapshot(&first, &out_file).expect("publish first snapshot");
    let first_bytes = fs::read(&out_file).unwrap();

    let mut second = first.clone();
    second["entries"][0]["summary"] = json!("Updated snapshot for atomic replace regression.");
    publish_snapshot(&second, &out_file).expect("replace existing snapshot");
    let published = fs::read_to_string(&out_file).unwrap();
    assert_ne!(first_bytes.as_slice(), published.as_bytes());
    assert_eq!(
        published,
        format!("{}\n", serde_json::to_string(&second).unwrap())
    );
    let temp_leftovers = fs::read_dir(out_file.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".toolkit-"))
        .count();
    assert_eq!(temp_leftovers, 0);
}

#[test]
fn publish_snapshot_rejects_invalid_payload_without_touching_previous() {
    let tmp = TempDir::new("toolkit_publish_invalid");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let rev = seed_toolkit_repo(&repo);
    let source_repo = "https://github.com/Crescent12138/goldbach-grh-circle-toolkit";
    let good = build_snapshot(&repo, &rev, source_repo, true).expect("good snapshot");
    let out_file = tmp.path().join("out/toolkit-catalog.json");
    publish_snapshot(&good, &out_file).expect("publish good snapshot");
    let before = fs::read(&out_file).unwrap();

    let bad = json!({"schema_version": 2, "revision": rev, "entries": "not-an-array"});
    assert!(publish_snapshot(&bad, &out_file).is_err());
    assert_eq!(
        fs::read(&out_file).unwrap(),
        before,
        "an invalid candidate must never replace the published snapshot"
    );
    let temp_leftovers = fs::read_dir(out_file.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".toolkit-"))
        .count();
    assert_eq!(temp_leftovers, 0);
}

#[test]
fn build_snapshot_rejects_symlink_in_committed_tree() {
    let tmp = TempDir::new("toolkit_symlink");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let _rev1 = seed_toolkit_repo(&repo);

    // Stage a committed symlink (mode 120000) directly via git update-index so the test works on Windows and Linux.
    let blob_out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(b"../secret.json")
                .unwrap();
            child.wait_with_output()
        })
        .unwrap();
    let oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "120000",
            &oid,
            "docs/catalog.d/evil_link.json",
        ],
    );
    git(&repo, &["commit", "-q", "-m", "add symlink"]);
    let rev2 = git(&repo, &["rev-parse", "HEAD"]);

    let err = build_snapshot(
        &repo,
        &rev2,
        "https://github.com/Crescent12138/goldbach-grh-circle-toolkit",
        true,
    )
    .unwrap_err();
    assert!(
        err.contains("expected regular file"),
        "unexpected error: {err}"
    );
}

#[test]
fn barrier_handles_null_tags_and_extraction_draft_guards_null_source() {
    let row = json!({
        "id": "EXT-1",
        "claim": "Claim",
        "tags": null,
        "terms": null
    });
    let entry = barrier_entry(row.as_object().unwrap(), Some("src")).expect("nullable tags ok");
    assert_eq!(entry["tags"], json!([]));

    let null_source_proof = json!({
        "status": "MERGED",
        "backend": "lean",
        "compiler_checked": true,
        "module_name": "Conjectures.Test",
        "merged_source": null
    });
    assert!(extraction_draft(&null_source_proof, 2).is_err());

    let valid_proof = json!({
        "status": "MERGED",
        "backend": "lean",
        "compiler_checked": true,
        "module_name": "Conjectures.Test",
        "merged_source": "lemma helper_a : True := trivial\nprivate theorem helper_b : True := trivial\ntheorem goal : True := trivial\n"
    });
    let draft = extraction_draft(&valid_proof, 2)
        .expect("valid draft")
        .expect("above threshold");
    assert_eq!(draft["module"], "Conjectures.Test");
    assert_eq!(draft["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(draft["candidates"][0]["name"], "helper_a");
    assert_eq!(draft["candidates"][1]["name"], "helper_b");
}
