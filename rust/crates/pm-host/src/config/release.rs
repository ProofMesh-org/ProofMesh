//! Release metadata discovery (`commit` and `deployed_at`) for `pm-host`.
//!
//! Precedence:
//! 1. Explicit environment variables (`PROOFMESH_BUILD_COMMIT`, `PROOFMESH_DEPLOYED_AT`)
//! 2. Explicit `PROOFMESH_RELEASE_FILE` (`pm-host.release` key=value or `release.json`)
//! 3. Compile-time `PROOFMESH_COMPILED_COMMIT` (embedded by `pm-host/build.rs`)
//! 4. Adjacent `<exe_dir>/pm-host.release`, staged binary name
//!    `pm-host-<sha>-<YYYYMMDDTHHMMSSZ>`, or `<exe_dir>/../release.json`
//!    (only when consistent with the known commit so a stale marker written
//!    after restart cannot misreport an older release).

use std::fs::File;
use std::io::Read;
use std::path::Path;

use pm_domain::{sanitize_build_commit, sanitize_deployed_at};
use serde_json::Value;

const MAX_RELEASE_FILE_BYTES: u64 = 16 * 1024;

/// Commit SHA embedded at compile time by `pm-host/build.rs`, if available.
pub(crate) fn compiled_commit() -> Option<String> {
    option_env!("PROOFMESH_COMPILED_COMMIT").and_then(sanitize_build_commit)
}

fn read_bounded_utf8(path: &Path) -> Result<String, String> {
    let file =
        File::open(path).map_err(|error| format!("cannot open release file {path:?}: {error}"))?;
    let mut limited = file.take(MAX_RELEASE_FILE_BYTES + 1);
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read release file {path:?}: {error}"))?;
    if (bytes.len() as u64) > MAX_RELEASE_FILE_BYTES {
        return Err(format!(
            "release file {path:?} exceeds {MAX_RELEASE_FILE_BYTES} bytes"
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("release file {path:?} is not valid UTF-8: {error}"))
}

/// Parses either a `pm-host.release` key=value file (`sha=...`, `deployed_at=...`)
/// or a production `release.json` object (`{"engine":"...","deployed_at":"..."}`).
pub(crate) fn parse_release_metadata_str(content: &str) -> (Option<String>, Option<String>) {
    let trimmed = content.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let commit = map
                .get("commit")
                .or_else(|| map.get("engine"))
                .or_else(|| map.get("sha"))
                .and_then(Value::as_str)
                .and_then(sanitize_build_commit);
            let deployed_at = map
                .get("deployed_at")
                .and_then(Value::as_str)
                .and_then(sanitize_deployed_at);
            return (commit, deployed_at);
        }
        return (None, None);
    }

    let mut commit = None;
    let mut deployed_at = None;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "sha" | "commit" | "engine" => {
                if commit.is_none() {
                    commit = sanitize_build_commit(value);
                }
            }
            "deployed_at" => {
                if deployed_at.is_none() {
                    deployed_at = sanitize_deployed_at(value);
                }
            }
            _ => {}
        }
    }
    (commit, deployed_at)
}

pub(crate) fn read_release_file(path: &Path) -> Result<(Option<String>, Option<String>), String> {
    let content = read_bounded_utf8(path)?;
    Ok(parse_release_metadata_str(&content))
}

/// Extracts `(short_sha, deployed_at)` from a staging binary filename such as
/// `pm-host-ae3e4bf61234-20261220T082735Z`.
pub(crate) fn parse_staging_binary_filename(file_name: &str) -> Option<(String, String)> {
    let rest = file_name.strip_prefix("pm-host-")?;
    let (sha_part, ts_part) = rest.split_once('-')?;
    if ts_part.contains('-') {
        return None;
    }
    let sha = sanitize_build_commit(sha_part)?;
    let deployed_at = sanitize_deployed_at(ts_part)?;
    Some((sha, deployed_at))
}

fn commit_matches(candidate: &str, expected: Option<&str>) -> bool {
    match expected {
        None => true,
        Some(exp) => exp == candidate || exp.starts_with(candidate) || candidate.starts_with(exp),
    }
}

fn prefer_longer_commit(current: Option<String>, candidate: Option<String>) -> Option<String> {
    match (current, candidate) {
        (None, cand) => cand,
        (Some(cur), Some(cand)) if cand.len() > cur.len() && cand.starts_with(&cur) => Some(cand),
        (Some(cur), _) => Some(cur),
    }
}

fn merge_release_file(path: &Path, commit: &mut Option<String>, deployed_at: &mut Option<String>) {
    let Ok((file_commit, file_deployed_at)) = read_release_file(path) else {
        return;
    };
    let consistent = file_commit
        .as_deref()
        .is_none_or(|cand| commit_matches(cand, commit.as_deref()));
    if !consistent {
        return;
    }
    *commit = prefer_longer_commit(commit.take(), file_commit);
    if deployed_at.is_none() {
        *deployed_at = file_deployed_at;
    }
}

/// Fills missing `commit` / `deployed_at` from compile-time and adjacent
/// release artifacts next to the running executable.
pub(crate) fn resolve_process_release_metadata(
    compiled: Option<&str>,
    exe_path: Option<&Path>,
    env_commit: Option<String>,
    env_deployed_at: Option<String>,
) -> (Option<String>, Option<String>) {
    let mut commit = env_commit.or_else(|| compiled.and_then(sanitize_build_commit));
    let mut deployed_at = env_deployed_at;

    let Some(exe) = exe_path else {
        return (commit, deployed_at);
    };

    if let Some(exe_dir) = exe.parent() {
        // 1. Staging release marker next to the installed binary: `<BIN_DIR>/pm-host.release`.
        merge_release_file(
            &exe_dir.join("pm-host.release"),
            &mut commit,
            &mut deployed_at,
        );

        // 2. Staging versioned binary name: `pm-host-<short_sha>-<YYYYMMDDTHHMMSSZ>`.
        if commit.is_none() || deployed_at.is_none() {
            if let Some((name_sha, name_ts)) = exe
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(parse_staging_binary_filename)
            {
                if commit_matches(&name_sha, commit.as_deref()) {
                    commit = prefer_longer_commit(commit, Some(name_sha));
                    if deployed_at.is_none() {
                        deployed_at = Some(name_ts);
                    }
                }
            }
        }

        // 3. Production release manifest one directory above `bin/pm-host`: `../release.json`.
        if commit.is_none() || deployed_at.is_none() {
            if let Some(release_root) = exe_dir.parent() {
                merge_release_file(
                    &release_root.join("release.json"),
                    &mut commit,
                    &mut deployed_at,
                );
            }
        }
    }

    (commit, deployed_at)
}
