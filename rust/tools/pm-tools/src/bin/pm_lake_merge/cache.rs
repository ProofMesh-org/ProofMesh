//! Content-addressed `.olean` incremental cache for `pm-lake-merge`.
//!
//! Security & soundness invariants:
//! - Never caches `Audit.lean` (`is_audit == true`); the kernel audit step
//!   always runs fresh through Lean to verify `frozen_statement` and axioms.
//! - Cross-run caching requires a verifiable compilation environment identity:
//!   a non-zero 64-hex `baseline_manifest_sha256` plus a live
//!   `env_fingerprint_sha256` derived from `lean --version`, the `lean` binary
//!   (and shared runtime if present), and the actual `.olean` artifacts and
//!   ancestor manifests across every `LEAN_PATH` directory. Updating Lean or
//!   baseline `.olean`s in-place at the same path automatically invalidates
//!   stale entries; if the environment cannot be verified, callers fall back to
//!   cold compilation.
//! - Cache keys bind toolchain, `baseline_manifest_sha256`,
//!   `env_fingerprint_sha256`, module name/path, verified source SHA-256, and
//!   the sorted list of direct dependency `(module_name, olean_sha256)`
//!   digests. Any upstream edit automatically cascades invalidation to
//!   downstream modules while untouched subtrees reuse verified `.olean`
//!   artifacts.
//! - Every cache read verifies the stored `.olean` SHA-256 and byte length
//!   before copying atomically into `build_dir`; missing or corrupted entries
//!   fall back cleanly to fresh compilation without failing verification.
//! - `cache_dir` is never mounted into `bwrap`: `pm-lake-merge` restores into
//!   `build_dir` before compilation and stores from `build_dir` after exit 0.

use super::sandbox::derive_lean_sysroot;
use pm_service::verifier::assembly::multi_file::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_FORMAT_VERSION: u32 = 1;
pub const DEFAULT_CACHE_MAX_MB: u64 = 4096;
/// Directories whose compiled `.olean*` files total at most this threshold are
/// full-content SHA-256 hashed into `env_fingerprint_sha256` (guaranteeing
/// detection of in-place same-size/same-tick rewrites). Larger directories
/// (e.g. full Mathlib) fingerprint sorted `(rel_path, len, mtime, ino, ctime)`
/// metadata plus ancestor `lake-manifest.json` / `lean-toolchain` digests.
const ENV_FULL_HASH_DIR_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ENV_FULL_HASH_BIN_MAX_BYTES: u64 = 64 * 1024 * 1024;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    base_lean_path: &str,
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

    let raw_lean_path = base_lean_path.trim();
    if raw_lean_path.is_empty() {
        return Err("base_lean_path is empty".into());
    }
    let raw_dirs: Vec<PathBuf> = std::env::split_paths(raw_lean_path)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    if raw_dirs.is_empty() {
        return Err("base_lean_path contains no directories".into());
    }

    let mut dir_digests: Vec<serde_json::Value> = Vec::with_capacity(raw_dirs.len());
    let mut ancestor_manifests: BTreeMap<String, String> = BTreeMap::new();
    let mut total_olean_files: usize = 0;

    for dir in &raw_dirs {
        let dir_canon = fs::canonicalize(dir)
            .map_err(|e| format!("canonicalize LEAN_PATH entry {}: {e}", dir.display()))?;
        if !dir_canon.is_dir() {
            return Err(format!(
                "LEAN_PATH entry {} is not a directory",
                dir_canon.display()
            ));
        }

        // Capture any enclosing Lake manifest / toolchain files (up to 4 parent levels).
        let mut anc = Some(dir_canon.as_path());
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
        collect_olean_artifacts(&dir_canon, &mut artifacts, &mut dir_bytes)?;
        artifacts.sort_by(|a, b| a.0.cmp(&b.0));
        total_olean_files = total_olean_files.saturating_add(artifacts.len());

        let (mode, entries_digest) = if dir_bytes <= ENV_FULL_HASH_DIR_MAX_BYTES {
            let mut lines = String::new();
            for (rel, path, meta) in &artifacts {
                let bytes = fs::read(path)
                    .map_err(|e| format!("read baseline artifact {}: {e}", path.display()))?;
                lines.push_str(rel);
                lines.push('\t');
                lines.push_str(&meta.len().to_string());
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
            "path": dir_canon.to_string_lossy(),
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
        "base_lean_path_raw": raw_lean_path,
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

fn collect_olean_artifacts(
    root: &Path,
    out: &mut Vec<(String, PathBuf, fs::Metadata)>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("read LEAN_PATH dir {}: {e}", dir.display()))?;
        for entry_res in entries {
            let entry =
                entry_res.map_err(|e| format!("iterate LEAN_PATH dir {}: {e}", dir.display()))?;
            let path = entry.path();
            let ft = entry
                .file_type()
                .map_err(|e| format!("file_type {}: {e}", path.display()))?;
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() && !ft.is_symlink() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !(name.ends_with(".olean")
                || name.ends_with(".olean.server")
                || name.ends_with(".olean.private"))
            {
                continue;
            }
            let meta = fs::metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
            if !meta.is_file() {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            *total_bytes = total_bytes.saturating_add(meta.len());
            out.push((rel, path, meta));
        }
    }
    Ok(())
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

#[derive(Debug, Clone)]
pub struct CacheConfig {
    pub dir: PathBuf,
    /// Maximum total bytes retained across `.olean` and `.meta.json` files.
    /// `0` disables automatic LRU pruning.
    pub max_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CacheKeyInput<'a> {
    pub toolchain: &'a str,
    pub baseline_manifest_sha256: &'a str,
    pub env_fingerprint_sha256: &'a str,
    pub module_name: &'a str,
    pub rel_path: &'a str,
    pub source_sha256: &'a str,
    pub dep_olean_sha256s: &'a [(String, String)],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheMeta {
    schema: u32,
    key: String,
    module_name: String,
    olean_sha256: String,
    size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct OleanCache {
    root: PathBuf,
    max_bytes: u64,
}

impl OleanCache {
    pub fn open(config: CacheConfig) -> Result<Self, String> {
        let v1 = config.dir.join("v1");
        fs::create_dir_all(&v1)
            .map_err(|e| format!("create olean cache dir {}: {e}", v1.display()))?;
        Ok(Self {
            root: config.dir,
            max_bytes: config.max_bytes,
        })
    }

    pub fn open_checked(
        config: CacheConfig,
        project_canon: &Path,
        build_canon: &Path,
    ) -> Result<Self, String> {
        let cache = Self::open(config)?;
        let cache_canon = fs::canonicalize(cache.root())
            .map_err(|e| format!("canonicalize cache_dir {}: {e}", cache.root().display()))?;
        if cache_canon.starts_with(project_canon) || project_canon.starts_with(&cache_canon) {
            return Err(
                "cache_dir must be separate from project_dir so project sources remain strictly read-only"
                    .into(),
            );
        }
        if cache_canon.starts_with(build_canon) || build_canon.starts_with(&cache_canon) {
            return Err(
                "cache_dir must be separate from build_dir so sandboxed builds never access cache_dir"
                    .into(),
            );
        }
        Ok(cache)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn compute_key(input: &CacheKeyInput<'_>) -> String {
        let mut sorted_deps: Vec<(&str, &str)> = input
            .dep_olean_sha256s
            .iter()
            .map(|(name, hash)| (name.as_str(), hash.as_str()))
            .collect();
        sorted_deps.sort_unstable();
        let canonical = serde_json::json!({
            "schema": CACHE_FORMAT_VERSION,
            "toolchain": input.toolchain,
            "baseline_manifest_sha256": input.baseline_manifest_sha256.to_ascii_lowercase(),
            "env_fingerprint_sha256": input.env_fingerprint_sha256,
            "module_name": input.module_name,
            "rel_path": input.rel_path,
            "source_sha256": input.source_sha256,
            "deps": sorted_deps,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }

    fn entry_paths(&self, key: &str) -> Option<(PathBuf, PathBuf)> {
        if !is_sha256_hex(key) {
            return None;
        }
        let shard = self.root.join("v1").join(&key[..2]);
        Some((
            shard.join(format!("{key}.olean")),
            shard.join(format!("{key}.meta.json")),
        ))
    }

    /// Attempts to restore a verified `.olean` from cache into `dest_olean`.
    /// Returns `Some(olean_sha256)` on a verified hit, or `None` on miss/corruption.
    pub fn restore(&self, key: &str, dest_olean: &Path) -> Option<String> {
        let (olean_path, meta_path) = self.entry_paths(key)?;
        let meta_bytes = fs::read(&meta_path).ok()?;
        let meta: CacheMeta = match serde_json::from_slice(&meta_bytes) {
            Ok(m) => m,
            Err(_) => {
                let _ = fs::remove_file(&meta_path);
                let _ = fs::remove_file(&olean_path);
                return None;
            }
        };
        if meta.schema != CACHE_FORMAT_VERSION
            || meta.key != key
            || meta.size_bytes == 0
            || !is_sha256_hex(&meta.olean_sha256)
        {
            let _ = fs::remove_file(&meta_path);
            let _ = fs::remove_file(&olean_path);
            return None;
        }
        let olean_bytes = match fs::read(&olean_path) {
            Ok(b) => b,
            Err(_) => {
                let _ = fs::remove_file(&meta_path);
                return None;
            }
        };
        if olean_bytes.len() as u64 != meta.size_bytes
            || sha256_hex(&olean_bytes) != meta.olean_sha256
        {
            let _ = fs::remove_file(&meta_path);
            let _ = fs::remove_file(&olean_path);
            return None;
        }
        if atomic_write_bytes(dest_olean, &olean_bytes).is_err() {
            return None;
        }
        touch_mtime(&meta_path);
        touch_mtime(&olean_path);
        Some(meta.olean_sha256)
    }

    /// Computes `olean_sha256` from `built_olean` and stores it atomically in
    /// the cache. Returns the computed `olean_sha256` on success.
    pub fn store(
        &self,
        key: &str,
        module_name: &str,
        built_olean: &Path,
    ) -> Result<String, String> {
        let bytes = fs::read(built_olean)
            .map_err(|e| format!("read built olean {}: {e}", built_olean.display()))?;
        if bytes.is_empty() {
            return Err(format!("built olean {} is empty", built_olean.display()));
        }
        let olean_sha256 = sha256_hex(&bytes);
        let Some((olean_path, meta_path)) = self.entry_paths(key) else {
            return Err(format!("invalid cache key {key:?}"));
        };
        if let Some(parent) = olean_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create cache shard {}: {e}", parent.display()))?;
        }
        atomic_write_bytes(&olean_path, &bytes)?;
        let meta = CacheMeta {
            schema: CACHE_FORMAT_VERSION,
            key: key.to_owned(),
            module_name: module_name.to_owned(),
            olean_sha256: olean_sha256.clone(),
            size_bytes: bytes.len() as u64,
        };
        let meta_json = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
        if let Err(e) = atomic_write_bytes(&meta_path, &meta_json) {
            let _ = fs::remove_file(&olean_path);
            return Err(e);
        }
        Ok(olean_sha256)
    }

    /// Evicts orphan/incomplete cache artifacts (such as `.olean` files left
    /// without `.meta.json` after a crash or disk-full failure, orphan
    /// `.meta.json` files, or leftover temp files) and oldest complete entries
    /// (by mtime) until total disk usage under `v1/` is within `max_bytes`.
    /// Returns the number of evicted entries (including removed orphans).
    pub fn prune_to_budget(&self) -> usize {
        if self.max_bytes == 0 {
            return 0;
        }
        let v1 = self.root.join("v1");
        let Ok(shards) = fs::read_dir(&v1) else {
            return 0;
        };
        struct CompleteEntry {
            olean: PathBuf,
            meta: PathBuf,
            bytes: u64,
            mtime: SystemTime,
        }
        struct OrphanFile {
            path: PathBuf,
            bytes: u64,
        }
        #[derive(Default)]
        struct PartialPair {
            olean: Option<(PathBuf, u64, SystemTime)>,
            meta: Option<(PathBuf, u64, SystemTime)>,
        }

        let mut complete_entries: Vec<CompleteEntry> = Vec::new();
        let mut orphans: Vec<OrphanFile> = Vec::new();
        let mut total_bytes: u64 = 0;

        for shard in shards.flatten() {
            let shard_path = shard.path();
            let Ok(ft) = shard.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                let bytes = shard.metadata().map(|m| m.len()).unwrap_or(0);
                total_bytes = total_bytes.saturating_add(bytes);
                orphans.push(OrphanFile {
                    path: shard_path,
                    bytes,
                });
                continue;
            }

            let Ok(files) = fs::read_dir(&shard_path) else {
                continue;
            };
            let mut by_stem: BTreeMap<String, PartialPair> = BTreeMap::new();

            for file in files.flatten() {
                let path = file.path();
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let len = meta.len();
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(len);

                let file_name = file.file_name();
                let Some(name) = file_name.to_str() else {
                    orphans.push(OrphanFile { path, bytes: len });
                    continue;
                };
                if let Some(stem) = name.strip_suffix(".meta.json") {
                    by_stem.entry(stem.to_owned()).or_default().meta = Some((path, len, mtime));
                } else if let Some(stem) = name.strip_suffix(".olean") {
                    by_stem.entry(stem.to_owned()).or_default().olean = Some((path, len, mtime));
                } else {
                    orphans.push(OrphanFile { path, bytes: len });
                }
            }

            for (_stem, pair) in by_stem {
                match (pair.olean, pair.meta) {
                    (Some((olean, olean_len, olean_mtime)), Some((meta, meta_len, meta_mtime))) => {
                        complete_entries.push(CompleteEntry {
                            olean,
                            meta,
                            bytes: olean_len.saturating_add(meta_len),
                            mtime: meta_mtime.max(olean_mtime),
                        });
                    }
                    (Some((olean, olean_len, _)), None) => {
                        orphans.push(OrphanFile {
                            path: olean,
                            bytes: olean_len,
                        });
                    }
                    (None, Some((meta, meta_len, _))) => {
                        orphans.push(OrphanFile {
                            path: meta,
                            bytes: meta_len,
                        });
                    }
                    (None, None) => {}
                }
            }
        }

        // Remove unusable orphan / incomplete files first so they never bypass
        // the disk budget or evict healthy cache entries unnecessarily.
        let mut evicted = 0usize;
        for orphan in orphans {
            if fs::remove_file(&orphan.path).is_ok() {
                total_bytes = total_bytes.saturating_sub(orphan.bytes);
                evicted += 1;
            }
        }

        if total_bytes <= self.max_bytes {
            return evicted;
        }
        complete_entries.sort_by_key(|e| e.mtime);
        for entry in complete_entries {
            if total_bytes <= self.max_bytes {
                break;
            }
            let _ = fs::remove_file(&entry.meta);
            let _ = fs::remove_file(&entry.olean);
            total_bytes = total_bytes.saturating_sub(entry.bytes);
            evicted += 1;
        }
        evicted
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{seq}",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact"),
        std::process::id()
    );
    let tmp_path = dest.with_file_name(tmp_name);
    let write_res = (|| -> Result<(), String> {
        let mut f = File::create(&tmp_path)
            .map_err(|e| format!("create temp {}: {e}", tmp_path.display()))?;
        f.write_all(bytes)
            .map_err(|e| format!("write temp {}: {e}", tmp_path.display()))?;
        f.flush()
            .map_err(|e| format!("flush temp {}: {e}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, dest) {
        // On Windows, fs::rename may fail if destination exists concurrently.
        let _ = fs::remove_file(dest);
        if let Err(e2) = fs::rename(&tmp_path, dest) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("rename to {}: {e} / {e2}", dest.display()));
        }
    }
    Ok(())
}

fn touch_mtime(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample_key(src_hash: &str, deps: &[(String, String)]) -> String {
        OleanCache::compute_key(&CacheKeyInput {
            toolchain: "leanprover/lean4:v4.36.0",
            baseline_manifest_sha256: &"a".repeat(64),
            env_fingerprint_sha256: &"b".repeat(64),
            module_name: "ProofMeshTask.Node_n1",
            rel_path: "ProofMeshTask/Node_n1.lean",
            source_sha256: src_hash,
            dep_olean_sha256s: deps,
        })
    }

    #[test]
    fn key_is_order_independent_for_deps_and_invalidates_on_any_input_change() {
        let deps_a = vec![
            ("ProofMeshTask.Node_n2".into(), "2".repeat(64)),
            ("ProofMeshTask.Shared".into(), "1".repeat(64)),
        ];
        let deps_b = vec![
            ("ProofMeshTask.Shared".into(), "1".repeat(64)),
            ("ProofMeshTask.Node_n2".into(), "2".repeat(64)),
        ];
        let k1 = sample_key(&"c".repeat(64), &deps_a);
        let k2 = sample_key(&"c".repeat(64), &deps_b);
        assert_eq!(k1, k2);

        let k_src = sample_key(&"d".repeat(64), &deps_a);
        assert_ne!(k1, k_src);

        let deps_changed = vec![
            ("ProofMeshTask.Shared".into(), "9".repeat(64)),
            ("ProofMeshTask.Node_n2".into(), "2".repeat(64)),
        ];
        let k_dep = sample_key(&"c".repeat(64), &deps_changed);
        assert_ne!(k1, k_dep);
    }

    #[test]
    fn store_restore_corrupt_recovery_and_lru_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = OleanCache::open(CacheConfig {
            dir: tmp.path().join("cache"),
            max_bytes: 512,
        })
        .unwrap();

        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let built1 = build.join("m1.olean");
        fs::write(&built1, b"olean-payload-1").unwrap();

        let key1 = sample_key(&"1".repeat(64), &[]);
        let h1 = cache
            .store(&key1, "ProofMeshTask.Node_n1", &built1)
            .unwrap();
        assert_eq!(h1, sha256_hex(b"olean-payload-1"));

        let restored1 = build.join("restored1.olean");
        assert_eq!(
            cache.restore(&key1, &restored1).as_deref(),
            Some(h1.as_str())
        );
        assert_eq!(fs::read(&restored1).unwrap(), b"olean-payload-1");

        // Corrupt cached olean -> restore must reject and clean up without panicking.
        let (cached_olean, _) = cache.entry_paths(&key1).unwrap();
        fs::write(&cached_olean, b"tampered-bytes!").unwrap();
        let restored_bad = build.join("restored_bad.olean");
        assert!(cache.restore(&key1, &restored_bad).is_none());
        assert!(!restored_bad.exists());
        assert!(!cached_olean.exists());

        // LRU pruning keeps newest entries within budget.
        let big = vec![b'x'; 260];
        let mut keys = Vec::new();
        for i in 0..3u8 {
            let k = sample_key(&format!("{i}").repeat(64), &[]);
            let p = build.join(format!("big_{i}.olean"));
            fs::write(&p, &big).unwrap();
            cache.store(&k, &format!("M{i}"), &p).unwrap();
            let (olean_path, meta_path) = cache.entry_paths(&k).unwrap();
            let past = SystemTime::now() - Duration::from_secs(60 * (3 - u64::from(i)));
            for p in [&meta_path, &olean_path] {
                let f = OpenOptions::new().write(true).open(p).unwrap();
                let _ = f.set_modified(past);
            }
            keys.push(k);
        }
        let evicted = cache.prune_to_budget();
        assert!(
            evicted >= 2,
            "expected at least 2 oldest entries evicted, got {evicted}"
        );
        assert!(cache.restore(&keys[0], &build.join("out0.olean")).is_none());
        assert!(cache.restore(&keys[2], &build.join("out2.olean")).is_some());
    }

    #[test]
    fn prune_to_budget_cleans_orphan_oleans_and_accounts_for_their_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = OleanCache::open(CacheConfig {
            dir: tmp.path().join("cache"),
            max_bytes: 512,
        })
        .unwrap();

        // 1. Cache contains ONLY an orphan `.olean` (no `.meta.json`) exceeding budget.
        let orphan_key = sample_key(&"7".repeat(64), &[]);
        let (orphan_olean, orphan_meta) = cache.entry_paths(&orphan_key).unwrap();
        fs::create_dir_all(orphan_olean.parent().unwrap()).unwrap();
        fs::write(&orphan_olean, vec![b'z'; 700]).unwrap();
        assert!(!orphan_meta.exists());

        let evicted = cache.prune_to_budget();
        assert_eq!(evicted, 1, "orphan .olean must be cleaned up and counted");
        assert!(
            !orphan_olean.exists(),
            "orphan .olean must be deleted by prune_to_budget"
        );

        // 2. Orphan `.olean` + leftover `.tmp.` file alongside a healthy entry
        //    that fits within budget: orphans are removed and healthy entry is kept.
        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let good_src = build.join("good.olean");
        fs::write(&good_src, vec![b'g'; 128]).unwrap();
        let good_key = sample_key(&"8".repeat(64), &[]);
        cache
            .store(&good_key, "ProofMeshTask.Good", &good_src)
            .unwrap();

        fs::write(&orphan_olean, vec![b'z'; 400]).unwrap();
        let stray_tmp = orphan_olean.with_file_name(".stray.olean.tmp.999.1");
        fs::write(&stray_tmp, vec![b't'; 300]).unwrap();

        let evicted2 = cache.prune_to_budget();
        assert_eq!(evicted2, 2);
        assert!(!orphan_olean.exists());
        assert!(!stray_tmp.exists());
        assert!(
            cache
                .restore(&good_key, &build.join("good_out.olean"))
                .is_some(),
            "healthy entry within budget should remain after orphan cleanup"
        );
    }

    #[test]
    fn env_fingerprint_invalidates_on_same_path_baseline_or_lean_change() {
        let tmp = tempfile::tempdir().unwrap();
        let lean_bin = tmp.path().join("fake-lean");
        let base_dir = tmp.path().join("baseline");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(&lean_bin, b"lean-binary-v1").unwrap();
        fs::write(base_dir.join("BaseLib.olean"), b"olean-v1-same-len").unwrap();

        let lp = base_dir.to_string_lossy().into_owned();
        let fp1 =
            compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
        let fp1_again =
            compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
        assert_eq!(fp1, fp1_again);

        // Same path, same byte length, updated `.olean` content -> different fingerprint.
        fs::write(base_dir.join("BaseLib.olean"), b"olean-v2-same-len").unwrap();
        let fp2 =
            compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0, commit aaa)", &lp).unwrap();
        assert_ne!(fp1, fp2);

        // Same path, updated `lean --version` -> different fingerprint.
        let fp3 =
            compute_env_fingerprint(&lean_bin, "Lean (version 4.36.1, commit bbb)", &lp).unwrap();
        assert_ne!(fp2, fp3);

        // Unverifiable inputs fail closed.
        assert!(compute_env_fingerprint(&lean_bin, "", &lp).is_err());
        assert!(compute_env_fingerprint(&lean_bin, "Lean 4.36.0", "").is_err());
        assert!(!is_verifiable_baseline_sha256(&"0".repeat(64)));
        assert!(!is_verifiable_baseline_sha256("not-hex"));
        assert!(is_verifiable_baseline_sha256(&"a".repeat(64)));
    }
}
