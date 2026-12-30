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

use super::file_lock::ExclusiveLock;
use pm_service::verifier::assembly::multi_file::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

#[path = "cache/fingerprint.rs"]
mod fingerprint;
pub use fingerprint::{compute_env_fingerprint, is_verifiable_baseline_sha256};

const CACHE_FORMAT_VERSION: u32 = 2;
const CACHE_SCHEMA_DIR: &str = "v2";
const LEGACY_CACHE_SCHEMA_DIR: &str = "v1";
pub const DEFAULT_CACHE_MAX_MB: u64 = 4096;
/// Minimum age before an orphan `.tmp` or metadata-less `.olean` file is
/// eligible for cleanup by `prune_to_budget()`, protecting concurrent writers
/// sharing `--cache-dir`.
pub const DEFAULT_ORPHAN_GRACE: Duration = Duration::from_secs(300);

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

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

fn open_cache_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn try_acquire_prune_lock(root: &Path) -> Option<ExclusiveLock> {
    let file = open_cache_lock(&root.join(".prune.lock")).ok()?;
    #[cfg(unix)]
    let file = ExclusiveLock::try_acquire(file).ok()?;
    Some(file)
}

fn acquire_cache_lock(root: &Path) -> Result<ExclusiveLock, String> {
    let lock_path = root.join(".prune.lock");
    let file = open_cache_lock(&lock_path)
        .map_err(|e| format!("open cache lock {}: {e}", lock_path.display()))?;
    #[cfg(unix)]
    let file = ExclusiveLock::acquire(file)
        .map_err(|e| format!("acquire cache lock {}: {e}", lock_path.display()))?;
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
#[path = "cache/tests.rs"]
mod tests;
