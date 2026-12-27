//! Bounded, short-TTL negative cache for permanently invalid credential hashes.
//!
//! Security boundary:
//! - Stores only SHA-256 hex digests keyed by [`AuthCacheKind`], never raw tokens.
//! - Never caches positive authentication results (revocation and role demotion
//!   stay 0ms immediate).
//! - Never caches transient database errors or temporarily disabled members
//!   (role restoration stays 0ms immediate).
//! - Checks both monotonic wall-clock elapsed time and logical `now` seconds so
//!   backward clock steps fail open to the backing store instead of falsely
//!   rejecting credentials near an expiry boundary.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Maximum cached invalid hashes across all credential kinds.
pub const DEFAULT_NEGATIVE_CACHE_CAPACITY: usize = 8_192;
/// Default negative-cache TTL for permanently invalid PATs, web sessions, and
/// expired prover pulse sessions.
pub const DEFAULT_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
/// Shorter default negative-cache TTL for missing `prover_instances` rows.
pub const DEFAULT_INSTANCE_NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthCacheKind {
    MemberToken = 0,
    WebSession = 1,
    ProverInstance = 2,
    ProverPulse = 3,
}

impl AuthCacheKind {
    const COUNT: usize = 4;

    const fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy)]
struct NegativeEntry {
    inserted_at: Instant,
    recorded_now: f64,
    ttl: Duration,
}

impl NegativeEntry {
    fn is_valid(self, now: f64, wall_now: Instant) -> bool {
        if self.ttl.is_zero() || !now.is_finite() || now < self.recorded_now {
            return false;
        }
        let logical_elapsed = now - self.recorded_now;
        logical_elapsed < self.ttl.as_secs_f64()
            && wall_now.saturating_duration_since(self.inserted_at) < self.ttl
    }

    fn is_expired_for_prune(self, now: f64, wall_now: Instant) -> bool {
        if self.ttl.is_zero() || wall_now.saturating_duration_since(self.inserted_at) >= self.ttl {
            return true;
        }
        now.is_finite()
            && now >= self.recorded_now
            && (now - self.recorded_now) >= self.ttl.as_secs_f64()
    }
}

#[derive(Debug)]
struct CacheInner {
    buckets: [HashMap<String, NegativeEntry>; AuthCacheKind::COUNT],
}

impl Default for CacheInner {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| HashMap::new()),
        }
    }
}

impl CacheInner {
    fn total_len(&self) -> usize {
        self.buckets.iter().map(HashMap::len).sum()
    }

    fn prune_expired(&mut self, now: f64, wall_now: Instant) {
        for bucket in &mut self.buckets {
            bucket.retain(|_, entry| !entry.is_expired_for_prune(now, wall_now));
        }
    }

    fn evict_oldest(&mut self, evict_count: usize) {
        if evict_count == 0 {
            return;
        }
        let mut ages: Vec<(Instant, usize, String)> = Vec::with_capacity(self.total_len());
        for (idx, bucket) in self.buckets.iter().enumerate() {
            for (key, entry) in bucket {
                ages.push((entry.inserted_at, idx, key.clone()));
            }
        }
        if evict_count >= ages.len() {
            for bucket in &mut self.buckets {
                bucket.clear();
            }
            return;
        }
        ages.select_nth_unstable_by_key(evict_count, |(at, _, _)| *at);
        for (_, idx, key) in ages.into_iter().take(evict_count) {
            self.buckets[idx].remove(&key);
        }
    }
}

/// Bounded in-memory negative cache for permanently invalid credential hashes.
#[derive(Debug)]
pub struct NegativeAuthCache {
    max_entries: usize,
    default_ttl: Duration,
    inner: Mutex<CacheInner>,
}

impl Default for NegativeAuthCache {
    fn default() -> Self {
        Self::new(DEFAULT_NEGATIVE_CACHE_CAPACITY, DEFAULT_NEGATIVE_CACHE_TTL)
    }
}

impl NegativeAuthCache {
    pub fn new(max_entries: usize, default_ttl: Duration) -> Self {
        Self {
            max_entries,
            default_ttl,
            inner: Mutex::new(CacheInner::default()),
        }
    }

    pub fn default_ttl(&self) -> Duration {
        self.default_ttl
    }

    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .total_len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` iff `token_hash` is currently negative-cached for `kind` at `now`.
    /// Performs zero heap allocations on lookup.
    pub fn contains(&self, kind: AuthCacheKind, token_hash: &str, now: f64) -> bool {
        if self.max_entries == 0 || !now.is_finite() {
            return false;
        }
        let wall_now = Instant::now();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.buckets[kind.index()]
            .get(token_hash)
            .is_some_and(|entry| entry.is_valid(now, wall_now))
    }

    /// Records `token_hash` as permanently invalid for `kind` using `default_ttl`.
    pub fn insert(&self, kind: AuthCacheKind, token_hash: &str, now: f64) {
        self.insert_with_ttl(kind, token_hash, now, self.default_ttl);
    }

    /// Records `token_hash` as permanently invalid for `kind` using an explicit `ttl`.
    pub fn insert_with_ttl(&self, kind: AuthCacheKind, token_hash: &str, now: f64, ttl: Duration) {
        if self.max_entries == 0 || ttl.is_zero() || !now.is_finite() {
            return;
        }
        let wall_now = Instant::now();
        let entry = NegativeEntry {
            inserted_at: wall_now,
            recorded_now: now,
            ttl,
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let idx = kind.index();
        if let Some(existing) = guard.buckets[idx].get_mut(token_hash) {
            *existing = entry;
            return;
        }
        if guard.total_len() >= self.max_entries {
            guard.prune_expired(now, wall_now);
            let total = guard.total_len();
            if total >= self.max_entries {
                let target_free = (self.max_entries / 4).max(1);
                let needed = total + 1 - self.max_entries;
                guard.evict_oldest(needed.max(target_free).min(total));
            }
        }
        guard.buckets[idx].insert(token_hash.to_owned(), entry);
    }

    /// Removes `token_hash` from the negative cache for `kind`, if present.
    pub fn remove(&self, kind: AuthCacheKind, token_hash: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.buckets[kind.index()].remove(token_hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_kinds_and_respects_logical_and_monotonic_ttl() {
        let cache = NegativeAuthCache::new(16, Duration::from_secs(30));
        cache.insert(AuthCacheKind::MemberToken, "hash-a", 100.0);

        assert!(cache.contains(AuthCacheKind::MemberToken, "hash-a", 100.0));
        assert!(cache.contains(AuthCacheKind::MemberToken, "hash-a", 129.9));
        assert!(!cache.contains(AuthCacheKind::MemberToken, "hash-a", 130.0));
        assert!(!cache.contains(AuthCacheKind::WebSession, "hash-a", 105.0));
        assert!(!cache.contains(AuthCacheKind::ProverInstance, "hash-a", 105.0));
        // Backward clock / boundary time fails open to backing store.
        assert!(!cache.contains(AuthCacheKind::MemberToken, "hash-a", 99.9));

        cache.remove(AuthCacheKind::MemberToken, "hash-a");
        assert!(!cache.contains(AuthCacheKind::MemberToken, "hash-a", 105.0));
    }

    #[test]
    fn enforces_capacity_bound_by_pruning_then_evicting_oldest() {
        let cache = NegativeAuthCache::new(4, Duration::from_secs(30));
        for i in 0..20 {
            cache.insert(AuthCacheKind::MemberToken, &format!("h-{i}"), 100.0);
            assert!(cache.len() <= 4, "len {} exceeded cap 4", cache.len());
        }
        assert!(cache.contains(AuthCacheKind::MemberToken, "h-19", 100.0));
    }

    #[test]
    fn expires_by_wall_clock_even_with_constant_logical_now() {
        let cache = NegativeAuthCache::new(8, Duration::from_millis(20));
        cache.insert(AuthCacheKind::ProverPulse, "sess-1", 500.0);
        assert!(cache.contains(AuthCacheKind::ProverPulse, "sess-1", 500.0));
        std::thread::sleep(Duration::from_millis(35));
        assert!(!cache.contains(AuthCacheKind::ProverPulse, "sess-1", 500.0));
    }
}
