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
//! - Cache keys bind schema version (`v2`), `task_id`, toolchain,
//!   `baseline_manifest_sha256`, `env_fingerprint_sha256`, module name/path,
//!   verified source SHA-256, and for every direct dependency its
//!   `(module_name, olean_sha256, merkle_state_sha256)` tuple where
//!   `merkle_state_sha256 = SHA256(dep_cache_key || ":" || dep_olean_sha256)`.
//!   By induction over the DAG, every key cryptographically commits to the
//!   full transitive closure of all upstream sources and `.olean` bytes in
//!   O(V + E) time — even if an intermediate `.olean` happens to be byte-for-byte
//!   identical after an upstream change.
//! - Every cache read verifies the stored `.olean` SHA-256 and byte length
//!   before copying atomically into `build_dir`; missing or corrupted entries
//!   fall back cleanly to fresh compilation without failing verification.
//! - `cache_dir` is never mounted into `bwrap`: `pm-lake-merge` restores into
//!   `build_dir` before compilation and stores from `build_dir` after exit 0.

use super::sandbox::derive_lean_sysroot;
use pm_service::verifier::assembly::multi_file::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CACHE_FORMAT_VERSION: u32 = 2;
const CACHE_SCHEMA_DIR: &str = "v2";
const LEGACY_CACHE_SCHEMA_DIR: &str = "v1";
pub const DEFAULT_CACHE_MAX_MB: u64 = 4096;
/// Minimum age before an orphan `.tmp` or metadata-less `.olean` file is
/// eligible for cleanup by `prune_to_budget()`, protecting concurrent writers
/// sharing `--cache-dir`.
pub const DEFAULT_ORPHAN_GRACE: Duration = Duration::from_secs(300);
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

#[derive(Debug, Clone)]
pub struct CacheConfig {
    pub dir: PathBuf,
    /// Maximum total bytes retained across `.olean` and `.meta.json` files.
    /// `0` disables automatic LRU pruning.
    pub max_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CacheKeyInput<'a> {
    pub task_id: &'a str,
    pub toolchain: &'a str,
    pub baseline_manifest_sha256: &'a str,
    pub env_fingerprint_sha256: &'a str,
    pub lean_args: &'a [&'a str],
    pub module_name: &'a str,
    pub rel_path: &'a str,
    pub source_sha256: &'a str,
    /// Direct dependency tuples `(module_name, olean_sha256, merkle_state_sha256)`
    /// where `merkle_state_sha256 = OleanCache::compute_module_state(dep_key, dep_olean_sha256)`,
    /// transitively committing to every ancestor's source and `.olean` bytes.
    pub dep_states: &'a [(String, String, String)],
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
        let schema_dir = config.dir.join(CACHE_SCHEMA_DIR);
        fs::create_dir_all(&schema_dir)
            .map_err(|e| format!("create olean cache dir {}: {e}", schema_dir.display()))?;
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

    /// Computes a Merkle commitment for a verified/compiled module combining
    /// its full input key (which itself commits recursively to all transitive
    /// ancestors) with the exact `.olean` bytes produced on disk.
    pub fn compute_module_state(cache_key: &str, olean_sha256: &str) -> String {
        sha256_hex(format!("{cache_key}:{olean_sha256}").as_bytes())
    }

    pub fn compute_key(input: &CacheKeyInput<'_>) -> String {
        let mut sorted_deps: Vec<(&str, &str, &str)> = input
            .dep_states
            .iter()
            .map(|(name, olean_sha, merkle_sha)| {
                (name.as_str(), olean_sha.as_str(), merkle_sha.as_str())
            })
            .collect();
        sorted_deps.sort_unstable();
        let canonical = serde_json::json!({
            "schema": CACHE_FORMAT_VERSION,
            "task_id": input.task_id,
            "toolchain": input.toolchain,
            "baseline_manifest_sha256": input.baseline_manifest_sha256.to_ascii_lowercase(),
            "env_fingerprint_sha256": input.env_fingerprint_sha256,
            "lean_args": input.lean_args,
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
        let shard = self.root.join(CACHE_SCHEMA_DIR).join(&key[..2]);
        Some((
            shard.join(format!("{key}.olean")),
            shard.join(format!("{key}.meta.json")),
        ))
    }

    /// Attempts to restore a verified `.olean` from cache into `dest_olean`.
    /// Returns `Some(olean_sha256)` on a verified hit, or `None` on miss/corruption.
    pub fn restore(&self, key: &str, dest_olean: &Path) -> Option<String> {
        // Serialize reads with store/prune. Without this lock, a restore can
        // observe an old metadata file together with a replacement `.olean`,
        // then delete the replacement as if it were corrupt.
        let _cache_lock = acquire_cache_lock(&self.root).ok()?;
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
        // Ephemeral build_dir restore does not need `fdatasync` on every hit.
        if atomic_write_bytes(dest_olean, &olean_bytes, false).is_err() {
            return None;
        }
        touch_mtime(&meta_path);
        touch_mtime(&olean_path);
        Some(meta.olean_sha256)
    }

    /// Publish only the bytes whose digest was used by downstream cache keys.
    pub fn store(
        &self,
        key: &str,
        module_name: &str,
        built_olean: &Path,
        expected_sha256: &str,
    ) -> Result<(), String> {
        let bytes = fs::read(built_olean)
            .map_err(|e| format!("read built olean {}: {e}", built_olean.display()))?;
        if bytes.is_empty() {
            return Err(format!("built olean {} is empty", built_olean.display()));
        }
        if sha256_hex(&bytes) != expected_sha256 {
            return Err(format!(
                "built olean {} changed before publication",
                built_olean.display()
            ));
        }
        // Hold the same lock across the `.olean` and metadata pair. Pruning
        // and restores must never observe this pair half-written.
        let _cache_lock = acquire_cache_lock(&self.root)?;
        let Some((olean_path, meta_path)) = self.entry_paths(key) else {
            return Err(format!("invalid cache key {key:?}"));
        };
        if let Some(parent) = olean_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create cache shard {}: {e}", parent.display()))?;
        }
        atomic_write_bytes(&olean_path, &bytes, true)?;
        let meta = CacheMeta {
            schema: CACHE_FORMAT_VERSION,
            key: key.to_owned(),
            module_name: module_name.to_owned(),
            olean_sha256: expected_sha256.to_owned(),
            size_bytes: bytes.len() as u64,
        };
        let meta_json = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
        if let Err(e) = atomic_write_bytes(&meta_path, &meta_json, true) {
            let _ = fs::remove_file(&olean_path);
            return Err(e);
        }
        Ok(())
    }

    /// Evicts legacy `v1/` cache artifacts, stale orphan/incomplete `v2/` files
    /// older than [`DEFAULT_ORPHAN_GRACE`], and oldest complete entries (by
    /// mtime) until total disk usage under `v2/` is within `max_bytes`.
    /// Uses a non-blocking inter-process lock on `.prune.lock` so concurrent
    /// `pm-lake-merge` processes sharing `--cache-dir` never race during pruning.
    pub fn prune_to_budget(&self) -> usize {
        self.prune_to_budget_with_grace(DEFAULT_ORPHAN_GRACE)
    }

    pub fn prune_to_budget_with_grace(&self, orphan_grace: Duration) -> usize {
        let Some(_prune_lock) = try_acquire_prune_lock(&self.root) else {
            return 0;
        };

        // Always purge retired v1 schema directory so obsolete direct-deps-only
        // entries never consume disk space after upgrade to v2.
        let legacy_v1 = self.root.join(LEGACY_CACHE_SCHEMA_DIR);
        let mut evicted = usize::from(legacy_v1.exists() && fs::remove_dir_all(&legacy_v1).is_ok());

        if self.max_bytes == 0 {
            return evicted;
        }
        let active_dir = self.root.join(CACHE_SCHEMA_DIR);
        let Ok(shards) = fs::read_dir(&active_dir) else {
            return evicted;
        };
        let now = SystemTime::now();
        struct CompleteEntry {
            olean: PathBuf,
            meta: PathBuf,
            bytes: u64,
            mtime: SystemTime,
        }
        struct OrphanFile {
            path: PathBuf,
            bytes: u64,
            mtime: SystemTime,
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
                let meta = shard.metadata().ok();
                let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let mtime = meta
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                total_bytes = total_bytes.saturating_add(bytes);
                orphans.push(OrphanFile {
                    path: shard_path,
                    bytes,
                    mtime,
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
                    orphans.push(OrphanFile {
                        path,
                        bytes: len,
                        mtime,
                    });
                    continue;
                };
                if let Some(stem) = name.strip_suffix(".meta.json") {
                    by_stem.entry(stem.to_owned()).or_default().meta = Some((path, len, mtime));
                } else if let Some(stem) = name.strip_suffix(".olean") {
                    by_stem.entry(stem.to_owned()).or_default().olean = Some((path, len, mtime));
                } else {
                    orphans.push(OrphanFile {
                        path,
                        bytes: len,
                        mtime,
                    });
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
                    (Some((olean, olean_len, mtime)), None) => {
                        orphans.push(OrphanFile {
                            path: olean,
                            bytes: olean_len,
                            mtime,
                        });
                    }
                    (None, Some((meta, meta_len, mtime))) => {
                        orphans.push(OrphanFile {
                            path: meta,
                            bytes: meta_len,
                            mtime,
                        });
                    }
                    (None, None) => {}
                }
            }
        }

        // Remove stale orphan / incomplete files older than `orphan_grace` so
        // concurrent `store()` calls writing `.tmp` or `.olean` before
        // `.meta.json` are never clobbered mid-flight.
        for orphan in orphans {
            let age = now.duration_since(orphan.mtime).unwrap_or(Duration::ZERO);
            if age < orphan_grace {
                continue;
            }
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

fn try_acquire_prune_lock(root: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".prune.lock"))
        .ok()?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` owns the open descriptor for the duration of the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return None;
        }
    }
    Some(file)
}

fn acquire_cache_lock(root: &Path) -> Result<File, String> {
    let lock_path = root.join(".prune.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("open cache lock {}: {e}", lock_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` owns the open descriptor for the duration of the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(format!(
                "acquire cache lock {}: {}",
                lock_path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(file)
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn atomic_write_bytes(dest: &Path, bytes: &[u8], sync_data: bool) -> Result<(), String> {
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
        if sync_data {
            f.sync_data()
                .map_err(|e| format!("sync temp {}: {e}", tmp_path.display()))?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, dest) {
        #[cfg(windows)]
        {
            // On Windows, fs::rename fails if destination exists concurrently.
            let _ = fs::remove_file(dest);
            if let Err(e2) = fs::rename(&tmp_path, dest) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("rename to {}: {e} / {e2}", dest.display()));
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        {
            // On POSIX, rename atomically replaces `dest`; never delete a valid
            // existing `dest` when rename fails (e.g. ENOENT on tmp_path).
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("rename to {}: {e}", dest.display()));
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

    fn sample_key(src_hash: &str, deps: &[(String, String, String)]) -> String {
        OleanCache::compute_key(&CacheKeyInput {
            task_id: "L-sample-task",
            toolchain: "leanprover/lean4:v4.36.0",
            baseline_manifest_sha256: &"a".repeat(64),
            env_fingerprint_sha256: &"b".repeat(64),
            lean_args: &["-DautoImplicit=false"],
            module_name: "ProofMeshTask.Node_n1",
            rel_path: "ProofMeshTask/Node_n1.lean",
            source_sha256: src_hash,
            dep_states: deps,
        })
    }

    #[test]
    fn key_is_order_independent_for_deps_and_invalidates_on_any_input_change() {
        let deps_a = vec![
            (
                "ProofMeshTask.Node_n2".into(),
                "2".repeat(64),
                "d".repeat(64),
            ),
            (
                "ProofMeshTask.Shared".into(),
                "1".repeat(64),
                "e".repeat(64),
            ),
        ];
        let deps_b = vec![
            (
                "ProofMeshTask.Shared".into(),
                "1".repeat(64),
                "e".repeat(64),
            ),
            (
                "ProofMeshTask.Node_n2".into(),
                "2".repeat(64),
                "d".repeat(64),
            ),
        ];
        let k1 = sample_key(&"c".repeat(64), &deps_a);
        let k2 = sample_key(&"c".repeat(64), &deps_b);
        assert_eq!(k1, k2);

        let k_src = sample_key(&"d".repeat(64), &deps_a);
        assert_ne!(k1, k_src);

        let deps_changed_olean = vec![
            (
                "ProofMeshTask.Shared".into(),
                "9".repeat(64),
                "e".repeat(64),
            ),
            (
                "ProofMeshTask.Node_n2".into(),
                "2".repeat(64),
                "d".repeat(64),
            ),
        ];
        assert_ne!(k1, sample_key(&"c".repeat(64), &deps_changed_olean));

        // Even when dep `.olean` bytes are unchanged, changing upstream Merkle state invalidates.
        let deps_changed_merkle = vec![
            (
                "ProofMeshTask.Shared".into(),
                "1".repeat(64),
                "f".repeat(64),
            ),
            (
                "ProofMeshTask.Node_n2".into(),
                "2".repeat(64),
                "d".repeat(64),
            ),
        ];
        assert_ne!(k1, sample_key(&"c".repeat(64), &deps_changed_merkle));

        // Different task_id or lean_args invalidates even with identical sources and deps.
        let k_other_task = OleanCache::compute_key(&CacheKeyInput {
            task_id: "L-other-task",
            toolchain: "leanprover/lean4:v4.36.0",
            baseline_manifest_sha256: &"a".repeat(64),
            env_fingerprint_sha256: &"b".repeat(64),
            lean_args: &["-DautoImplicit=false"],
            module_name: "ProofMeshTask.Node_n1",
            rel_path: "ProofMeshTask/Node_n1.lean",
            source_sha256: &"c".repeat(64),
            dep_states: &deps_a,
        });
        assert_ne!(k1, k_other_task);

        let k_other_args = OleanCache::compute_key(&CacheKeyInput {
            task_id: "L-sample-task",
            toolchain: "leanprover/lean4:v4.36.0",
            baseline_manifest_sha256: &"a".repeat(64),
            env_fingerprint_sha256: &"b".repeat(64),
            lean_args: &["-DautoImplicit=true"],
            module_name: "ProofMeshTask.Node_n1",
            rel_path: "ProofMeshTask/Node_n1.lean",
            source_sha256: &"c".repeat(64),
            dep_states: &deps_a,
        });
        assert_ne!(k1, k_other_args);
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
        let h1 = sha256_hex(b"olean-payload-1");
        assert!(cache
            .store(
                &key1,
                "ProofMeshTask.Node_n1",
                &built1,
                &sha256_hex(b"other")
            )
            .is_err());
        assert!(cache.restore(&key1, &build.join("unexpected")).is_none());
        cache
            .store(&key1, "ProofMeshTask.Node_n1", &built1, &h1)
            .unwrap();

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
            cache
                .store(&k, &format!("M{i}"), &p, &sha256_hex(&big))
                .unwrap();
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

        // 1. Fresh orphan `.olean` (within 300s grace period) MUST NOT be deleted
        //    so concurrent `store()` writers are never clobbered mid-flight.
        let orphan_key = sample_key(&"7".repeat(64), &[]);
        let (orphan_olean, orphan_meta) = cache.entry_paths(&orphan_key).unwrap();
        fs::create_dir_all(orphan_olean.parent().unwrap()).unwrap();
        fs::write(&orphan_olean, vec![b'z'; 700]).unwrap();
        assert!(!orphan_meta.exists());

        assert_eq!(
            cache.prune_to_budget(),
            0,
            "fresh orphan .olean within grace period must be preserved"
        );
        assert!(orphan_olean.exists());

        // Age the orphan past the 300s grace window -> now evicted cleanly.
        let stale_mtime = SystemTime::now() - Duration::from_secs(600);
        let _ = OpenOptions::new()
            .write(true)
            .open(&orphan_olean)
            .unwrap()
            .set_modified(stale_mtime);
        let evicted = cache.prune_to_budget();
        assert_eq!(evicted, 1, "expired orphan .olean must be cleaned up");
        assert!(
            !orphan_olean.exists(),
            "expired orphan .olean must be deleted by prune_to_budget"
        );

        // 2. Expired orphan `.olean` + expired `.tmp.` alongside a healthy entry
        //    and a fresh `.tmp.` file: expired orphans are removed, fresh `.tmp.`
        //    and healthy entry are preserved.
        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let good_src = build.join("good.olean");
        fs::write(&good_src, vec![b'g'; 128]).unwrap();
        let good_key = sample_key(&"8".repeat(64), &[]);
        cache
            .store(
                &good_key,
                "ProofMeshTask.Good",
                &good_src,
                &sha256_hex(&[b'g'; 128]),
            )
            .unwrap();

        fs::write(&orphan_olean, vec![b'z'; 400]).unwrap();
        let _ = OpenOptions::new()
            .write(true)
            .open(&orphan_olean)
            .unwrap()
            .set_modified(stale_mtime);
        let stray_tmp = orphan_olean.with_file_name(".stray.olean.tmp.999.1");
        fs::write(&stray_tmp, vec![b't'; 300]).unwrap();
        let _ = OpenOptions::new()
            .write(true)
            .open(&stray_tmp)
            .unwrap()
            .set_modified(stale_mtime);
        let fresh_tmp = orphan_olean.with_file_name(".active.olean.tmp.999.2");
        fs::write(&fresh_tmp, vec![b'f'; 32]).unwrap();

        let evicted2 = cache.prune_to_budget();
        assert_eq!(evicted2, 2);
        assert!(!orphan_olean.exists());
        assert!(!stray_tmp.exists());
        assert!(
            fresh_tmp.exists(),
            "fresh in-flight .tmp must not be deleted"
        );
        assert!(
            cache
                .restore(&good_key, &build.join("good_out.olean"))
                .is_some(),
            "healthy entry within budget should remain after orphan cleanup"
        );

        // 3. Schema v1 metadata in active dir safely misses and is cleaned up.
        let v1_key = sample_key(&"9".repeat(64), &[]);
        let (v1_olean, v1_meta) = cache.entry_paths(&v1_key).unwrap();
        fs::create_dir_all(v1_olean.parent().unwrap()).unwrap();
        fs::write(&v1_olean, b"old-v1-olean").unwrap();
        let old_meta = serde_json::json!({
            "schema": 1,
            "key": v1_key,
            "module_name": "ProofMeshTask.Old",
            "olean_sha256": sha256_hex(b"old-v1-olean"),
            "size_bytes": 12
        });
        fs::write(&v1_meta, old_meta.to_string()).unwrap();
        assert!(
            cache
                .restore(&v1_key, &build.join("v1_out.olean"))
                .is_none(),
            "schema v1 entry must miss under CACHE_FORMAT_VERSION=2"
        );
        assert!(!v1_meta.exists() && !v1_olean.exists());
    }

    #[cfg(unix)]
    #[test]
    fn prune_skips_when_another_cache_operation_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = OleanCache::open(CacheConfig {
            dir: tmp.path().join("cache"),
            max_bytes: 1,
        })
        .unwrap();
        let held = acquire_cache_lock(cache.root()).unwrap();
        assert_eq!(cache.prune_to_budget(), 0);
        drop(held);
    }

    #[cfg(unix)]
    #[test]
    fn failed_posix_rename_does_not_remove_existing_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let destination = tmp.path().join("destination");
        fs::create_dir(&destination).unwrap();

        assert!(atomic_write_bytes(&destination, b"new", true).is_err());
        assert!(destination.is_dir());
    }

    #[test]
    fn env_fingerprint_invalidates_on_same_path_baseline_or_lean_change() {
        let tmp = tempfile::tempdir().unwrap();
        let lean_bin = tmp.path().join("fake-lean");
        let base_dir = tmp.path().join("baseline");
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(&lean_bin, b"lean-binary-v1").unwrap();
        fs::write(base_dir.join("BaseLib.olean"), b"olean-v1-same-len").unwrap();

        let lp = [base_dir.canonicalize().unwrap()];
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

        // Unverifiable inputs (including relative LEAN_PATH entries) fail closed.
        assert!(compute_env_fingerprint(&lean_bin, "", &lp).is_err());
        assert!(compute_env_fingerprint(&lean_bin, "Lean 4.36.0", &[]).is_err());
        assert!(
            compute_env_fingerprint(&lean_bin, "Lean 4.36.0", &["relative/lean_path".into()])
                .is_err()
        );
        assert!(!is_verifiable_baseline_sha256(&"0".repeat(64)));
        assert!(!is_verifiable_baseline_sha256("not-hex"));
        assert!(is_verifiable_baseline_sha256(&"a".repeat(64)));
    }

    #[cfg(unix)]
    #[test]
    fn env_fingerprint_tracks_logical_symlink_alias_retargeting() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let lean_bin = tmp.path().join("fake-lean");
        fs::write(&lean_bin, b"lean-bin").unwrap();

        let base_dir = tmp.path().join("lib/lean");
        let a_dir = base_dir.join("A");
        let b_dir = base_dir.join("B");
        fs::create_dir_all(&base_dir).unwrap();
        fs::create_dir_all(&a_dir).unwrap();
        fs::create_dir_all(&b_dir).unwrap();
        fs::write(base_dir.join("Std.olean"), b"std-v1").unwrap();
        fs::write(a_dir.join("Mod.olean"), b"module-from-a").unwrap();
        fs::write(b_dir.join("Mod.olean"), b"module-from-b").unwrap();

        let alias = base_dir.join("S");
        symlink(&a_dir, &alias).unwrap();

        let lp = [base_dir.canonicalize().unwrap()];
        let fp_a = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp).unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&b_dir, &alias).unwrap();
        let fp_b = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp).unwrap();
        assert_ne!(
            fp_a, fp_b,
            "retargeting S from A to B must change the fingerprint even after A and B were visited"
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_fingerprint_fails_closed_on_symlink_cycles() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let lean_bin = tmp.path().join("fake-lean");
        let base_dir = tmp.path().join("lib/lean");
        fs::write(&lean_bin, b"lean-bin").unwrap();
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(base_dir.join("Std.olean"), b"std-v1").unwrap();
        symlink(&base_dir, base_dir.join("Loop")).unwrap();

        let lp = [base_dir.canonicalize().unwrap()];
        let error = compute_env_fingerprint(&lean_bin, "Lean (version 4.36.0)", &lp)
            .expect_err("a genuine symlink cycle must fail closed");
        assert!(error.contains("symlink cycle"), "{error}");
    }
}
