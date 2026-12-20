//! Embeds the build git commit SHA into `pm-host` at compile time without
//! requiring extra build dependencies or workflow edits.

use std::path::Path;
use std::process::Command;

fn sanitize_commit(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if (7..=40).contains(&trimmed.len()) && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn git_stdout(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn emit_git_rerun_hints() {
    let Some(raw_head) = git_stdout(&["rev-parse", "--git-path", "HEAD"]) else {
        return;
    };
    let head = Path::new(raw_head.trim());
    if !head.is_file() {
        return;
    }
    println!("cargo:rerun-if-changed={}", head.display());
    if let Ok(contents) = std::fs::read_to_string(head) {
        if let Some(rel) = contents.trim().strip_prefix("ref:") {
            let ref_name = rel.trim();
            if let Some(raw_ref) = git_stdout(&["rev-parse", "--git-path", ref_name]) {
                let ref_path = Path::new(raw_ref.trim());
                if ref_path.is_file() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=PROOFMESH_BUILD_COMMIT");
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");

    let commit = std::env::var("PROOFMESH_BUILD_COMMIT")
        .ok()
        .and_then(|value| sanitize_commit(&value))
        .or_else(|| {
            std::env::var("GITHUB_SHA")
                .ok()
                .and_then(|value| sanitize_commit(&value))
        })
        .or_else(|| {
            emit_git_rerun_hints();
            git_stdout(&["rev-parse", "HEAD"]).and_then(|out| sanitize_commit(&out))
        });

    if let Some(sha) = commit {
        println!("cargo:rustc-env=PROOFMESH_COMPILED_COMMIT={sha}");
    }
}
