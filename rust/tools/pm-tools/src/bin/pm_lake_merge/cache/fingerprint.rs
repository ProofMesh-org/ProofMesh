//! Fingerprint the live Lean toolchain and ordered baseline search path.

use super::CACHE_FORMAT_VERSION;
use crate::sandbox::derive_lean_sysroot;
use pm_service::verifier::assembly::multi_file::sha256_hex;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Directories whose compiled `.olean*` files total at most this threshold are
/// full-content SHA-256 hashed into `env_fingerprint_sha256` (guaranteeing
/// detection of in-place same-size/same-tick rewrites). Larger directories
/// (e.g. full Mathlib) fingerprint sorted `(rel_path, len, mtime, ino, ctime)`
/// metadata plus ancestor `lake-manifest.json` / `lean-toolchain` digests.
const ENV_FULL_HASH_DIR_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ENV_FULL_HASH_BIN_MAX_BYTES: u64 = 64 * 1024 * 1024;
// Symlink aliases are intentionally walked under each logical path so a
// retargeted alias changes the environment fingerprint. These bounds keep a
// malicious symlink DAG from turning fingerprinting into an unbounded walk.
const MAX_ENV_WALK_ENTRIES: usize = 1_000_000;
const MAX_ENV_WALK_DIRECTORIES: usize = 100_000;
const MAX_ENV_WALK_DEPTH: usize = 256;

/// Returns `true` iff `s` is a valid 64-character hex SHA-256 digest and is NOT
/// the all-zero placeholder (`"0".repeat(64)`).
pub fn is_verifiable_baseline_sha256(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.len() == 64
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        && trimmed.bytes().any(|b| b != b'0')
}

/// Computes a verifiable SHA-256 fingerprint of the live Lean compilation
/// environment from:
/// 1. `lean_version_stdout` (non-empty output from running `lean_bin --version`)
/// 2. `lean_bin` canonical path + content hash (or metadata if > 64 MiB) and
///    optional `libleanshared` metadata in the derived sysroot
/// 3. Actual `.olean` / `.olean.server` / `.olean.private` files in every
///    directory of `base_lean_path` (in `LEAN_PATH` order), plus any ancestor
///    `lake-manifest.json` / `lean-toolchain` files.
///
/// Returns `Err` if any component cannot be positively verified so callers can
/// fail closed and fall back to cold compilation.
pub fn compute_env_fingerprint(
    lean_bin: &Path,
    lean_version_stdout: &str,
    base_lean_path: &[PathBuf],
) -> Result<String, String> {
    let version_trimmed = lean_version_stdout.trim();
    if version_trimmed.is_empty() {
        return Err("lean --version returned empty output".into());
    }

    let resolved_bin = resolve_executable_path(lean_bin);
    let lean_canon = fs::canonicalize(&resolved_bin)
        .map_err(|e| format!("canonicalize lean_bin {}: {e}", lean_bin.display()))?;
    let lean_meta = fs::metadata(&lean_canon)
        .map_err(|e| format!("stat lean_bin {}: {e}", lean_canon.display()))?;
    if !lean_meta.is_file() {
        return Err(format!("lean_bin {} is not a file", lean_canon.display()));
    }
    let lean_bin_digest = if lean_meta.len() <= ENV_FULL_HASH_BIN_MAX_BYTES {
        let bytes = fs::read(&lean_canon)
            .map_err(|e| format!("read lean_bin {}: {e}", lean_canon.display()))?;
        format!("sha256:{}", sha256_hex(&bytes))
    } else {
        format!("meta:{}", file_meta_token(&lean_meta))
    };

    let mut sysroot_libs: Vec<(String, String)> = Vec::new();
    for candidate_bin in [lean_canon.as_path(), lean_bin] {
        if let Some(sysroot) = derive_lean_sysroot(candidate_bin) {
            for rel in [
                "lib/lean/libleanshared.so",
                "lib/lean/libleanshared.dylib",
                "bin/libleanshared.dll",
            ] {
                let p = sysroot.join(rel);
                if let Ok(m) = fs::metadata(&p) {
                    let key = fs::canonicalize(&p)
                        .unwrap_or(p)
                        .to_string_lossy()
                        .into_owned();
                    let tok = file_meta_token(&m);
                    if !sysroot_libs.iter().any(|(k, _)| k == &key) {
                        sysroot_libs.push((key, tok));
                    }
                }
            }
        }
    }
    sysroot_libs.sort();

    if base_lean_path.is_empty() {
        return Err("base_lean_path is empty".into());
    }

    let mut dir_digests: Vec<serde_json::Value> = Vec::with_capacity(base_lean_path.len());
    let mut ancestor_manifests: BTreeMap<String, String> = BTreeMap::new();
    let mut total_olean_files: usize = 0;

    for dir in base_lean_path {
        if !dir.is_absolute() {
            return Err(format!(
                "LEAN_PATH entry {} must be an absolute path when caching is enabled",
                dir.display()
            ));
        }
        // Capture any enclosing Lake manifest / toolchain files (up to 4 parent levels).
        let mut anc = Some(dir.as_path());
        for _ in 0..=4 {
            let Some(cur) = anc else { break };
            for fname in ["lake-manifest.json", "lean-toolchain"] {
                let fpath = cur.join(fname);
                if let Ok(bytes) = fs::read(&fpath) {
                    let key = fs::canonicalize(&fpath)
                        .unwrap_or(fpath)
                        .to_string_lossy()
                        .into_owned();
                    ancestor_manifests
                        .entry(key)
                        .or_insert_with(|| sha256_hex(&bytes));
                }
            }
            anc = cur.parent();
        }

        let mut artifacts: Vec<(String, PathBuf, fs::Metadata)> = Vec::new();
        let mut dir_bytes: u64 = 0;
        collect_olean_artifacts(dir, &mut artifacts, &mut dir_bytes)?;
        artifacts.sort_by(|a, b| a.0.cmp(&b.0));
        total_olean_files = total_olean_files.saturating_add(artifacts.len());

        let (mode, entries_digest) = if dir_bytes <= ENV_FULL_HASH_DIR_MAX_BYTES {
            let mut lines = String::new();
            for (rel, path, meta) in &artifacts {
                let bytes = fs::read(path)
                    .map_err(|e| format!("read baseline artifact {}: {e}", path.display()))?;
                lines.push_str(rel);
                lines.push('\t');
                // Include ctime/inode on Unix even when hashing the payload:
                // writing different bytes and then restoring them can otherwise go unnoticed.
                lines.push_str(&file_meta_token(meta));
                lines.push('\t');
                lines.push_str(&sha256_hex(&bytes));
                lines.push('\n');
            }
            ("full", sha256_hex(lines.as_bytes()))
        } else {
            let mut lines = String::new();
            for (rel, _path, meta) in &artifacts {
                lines.push_str(rel);
                lines.push('\t');
                lines.push_str(&file_meta_token(meta));
                lines.push('\n');
            }
            ("meta", sha256_hex(lines.as_bytes()))
        };

        dir_digests.push(serde_json::json!({
            "path": dir,
            "count": artifacts.len(),
            "bytes": dir_bytes,
            "mode": mode,
            "digest": entries_digest,
        }));
    }

    if total_olean_files == 0 {
        return Err(
            "base_lean_path contains no compiled .olean artifacts to verify environment".into(),
        );
    }

    let canonical = serde_json::json!({
        "schema": CACHE_FORMAT_VERSION,
        "lean_version": version_trimmed,
        "lean_bin_canon": lean_canon.to_string_lossy(),
        "lean_bin_digest": lean_bin_digest,
        "sysroot_libs": sysroot_libs,
        // Ordered canonical directories already bind the entire search path.
        // Distinguish entries written before build locking and deferred publication.
        "build_integrity": 1,
        "dirs": dir_digests,
        "ancestor_manifests": ancestor_manifests,
    });
    Ok(sha256_hex(canonical.to_string().as_bytes()))
}

fn resolve_executable_path(bin: &Path) -> PathBuf {
    if bin.components().count() > 1 || bin.is_file() {
        return bin.to_path_buf();
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return candidate;
            }
            #[cfg(windows)]
            {
                let exe = candidate.with_extension("exe");
                if exe.is_file() {
                    return exe;
                }
            }
        }
    }
    bin.to_path_buf()
}

fn directory_identity(path: &Path) -> Result<String, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|e| format!("canonicalize LEAN_PATH directory {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(&canonical)
            .map_err(|e| format!("stat LEAN_PATH directory {}: {e}", canonical.display()))?;
        Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        Ok(canonical.to_string_lossy().into_owned())
    }
}

fn collect_olean_artifacts(
    root: &Path,
    out: &mut Vec<(String, PathBuf, fs::Metadata)>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    struct WalkState<'a> {
        out: &'a mut Vec<(String, PathBuf, fs::Metadata)>,
        total_bytes: &'a mut u64,
        entries: usize,
        directories: usize,
    }

    fn visit_directory(
        dir: &Path,
        rel_prefix: &str,
        depth: usize,
        ancestors: &mut BTreeSet<String>,
        state: &mut WalkState<'_>,
    ) -> Result<(), String> {
        if depth > MAX_ENV_WALK_DEPTH {
            return Err(format!(
                "LEAN_PATH symlink traversal exceeded depth limit at {}",
                dir.display()
            ));
        }
        if state.directories >= MAX_ENV_WALK_DIRECTORIES {
            return Err("LEAN_PATH symlink traversal exceeded directory limit".into());
        }

        let identity = directory_identity(dir)?;
        if !ancestors.insert(identity.clone()) {
            return Err(format!(
                "symlink cycle detected while fingerprinting LEAN_PATH at {}",
                dir.display()
            ));
        }
        state.directories += 1;

        let result = (|| {
            let mut entries: Vec<_> = fs::read_dir(dir)
                .map_err(|e| format!("read LEAN_PATH dir {}: {e}", dir.display()))?
                .collect::<Result<_, _>>()
                .map_err(|e| format!("iterate LEAN_PATH dir {}: {e}", dir.display()))?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                state.entries += 1;
                if state.entries > MAX_ENV_WALK_ENTRIES {
                    return Err("LEAN_PATH symlink traversal exceeded entry limit".into());
                }

                let path = entry.path();
                let ft = entry
                    .file_type()
                    .map_err(|e| format!("file_type {}: {e}", path.display()))?;
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let rel = if rel_prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{rel_prefix}/{name}")
                };

                let is_directory = if ft.is_dir() {
                    true
                } else if ft.is_symlink() {
                    let target_meta = fs::metadata(&path).map_err(|e| {
                        format!("unverifiable symlink {} in LEAN_PATH: {e}", path.display())
                    })?;
                    target_meta.is_dir()
                } else {
                    false
                };
                if is_directory {
                    visit_directory(&path, &rel, depth + 1, ancestors, state)?;
                    continue;
                }
                if !ft.is_file() && !ft.is_symlink() {
                    continue;
                }
                if !(name.ends_with(".olean")
                    || name.ends_with(".olean.server")
                    || name.ends_with(".olean.private"))
                {
                    continue;
                }
                let meta =
                    fs::metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
                if !meta.is_file() {
                    continue;
                }
                *state.total_bytes = state.total_bytes.saturating_add(meta.len());
                state.out.push((rel, path, meta));
            }
            Ok(())
        })();

        ancestors.remove(&identity);
        result
    }

    let mut state = WalkState {
        out,
        total_bytes,
        entries: 0,
        directories: 0,
    };
    visit_directory(root, "", 0, &mut BTreeSet::new(), &mut state)
}

fn file_meta_token(meta: &fs::Metadata) -> String {
    let (mtime_sec, mtime_nsec) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}.{}:{}:{}.{}",
            meta.len(),
            mtime_sec,
            mtime_nsec,
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}.{}", meta.len(), mtime_sec, mtime_nsec)
    }
}
