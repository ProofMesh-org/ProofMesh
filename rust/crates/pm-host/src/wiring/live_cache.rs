//! Public TTL + bounded SWR snapshot caches and authenticated singleflight
//! coalescers for `/api/cluster/live`, `/api/leaderboard`, `/api/tasks`, and
//! `/api/dispatch/queue` (#890).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use pm_domain::DomainError;
use pm_router::LiveResponse;
use pm_service::live::{LeaderboardRevision, LiveSections, LiveSnapshot, TierSnapshot};
use serde_json::Value;

/// Upper bound for the stale-while-revalidate grace window when TTL > 0.
const MAX_SWR_WINDOW: Duration = Duration::from_secs(30);

pub(super) fn swr_window_for(ttl: Duration) -> Duration {
    if ttl.is_zero() {
        Duration::ZERO
    } else {
        ttl.saturating_mul(3).min(MAX_SWR_WINDOW)
    }
}

async fn encode_shared_live(snapshot: LiveSnapshot) -> Result<LiveResponse, DomainError> {
    tokio::task::spawn_blocking(move || LiveResponse::shared(snapshot))
        .await
        .map_err(|_| DomainError::Internal("live response encode interrupted".into()))?
}

/// Maps the 5 distinct `/api/cluster/live` section combinations to `0..=4`.
pub(crate) fn live_sections_index(sections: LiveSections) -> usize {
    match sections {
        LiveSections::Online => 4,
        LiveSections::Dashboard {
            tasks_summary,
            leaderboards,
        } => usize::from(tasks_summary) + 2 * usize::from(leaderboards),
    }
}

struct TtlCacheEntry<T> {
    completed: Instant,
    value: T,
}

struct TtlCacheState<T> {
    generation: u64,
    entry: Option<TtlCacheEntry<T>>,
    flight: Option<Weak<tokio::sync::OnceCell<Result<T, DomainError>>>>,
    swr_in_flight: bool,
}

impl<T> Default for TtlCacheState<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            entry: None,
            flight: None,
            swr_in_flight: false,
        }
    }
}

struct SwrResetGuard<T> {
    state: Arc<Mutex<TtlCacheState<T>>>,
    generation: u64,
    completed: bool,
}

impl<T> Drop for SwrResetGuard<T> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation == self.generation {
            state.swr_in_flight = false;
        }
    }
}

struct TtlFlightGuard<'a, T> {
    state: &'a Mutex<TtlCacheState<T>>,
    cell: Arc<tokio::sync::OnceCell<Result<T, DomainError>>>,
}

impl<T> Drop for TtlFlightGuard<'_, T> {
    fn drop(&mut self) {
        if self.cell.initialized() || Arc::strong_count(&self.cell) == 1 {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .flight
                .as_ref()
                .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&self.cell)))
            {
                state.flight = None;
            }
        }
    }
}

/// Single-slot TTL cache with foreground singleflight coalescing, bounded
/// stale-while-revalidate (SWR), and generation-fenced immediate invalidation.
///
/// When `ttl == Duration::ZERO`, every call bypasses caching and SWR directly.
pub(crate) struct TtlCache<T> {
    pub(crate) ttl: Duration,
    swr_window: Duration,
    state: Arc<Mutex<TtlCacheState<T>>>,
}

impl<T: Clone + Send + Sync + 'static> TtlCache<T> {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self::with_swr_window(ttl, swr_window_for(ttl))
    }

    pub(crate) fn with_swr_window(ttl: Duration, swr_window: Duration) -> Self {
        let swr_window = if ttl.is_zero() {
            Duration::ZERO
        } else {
            swr_window
        };
        Self {
            ttl,
            swr_window,
            state: Arc::new(Mutex::new(TtlCacheState::default())),
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.entry = None;
        state.flight = None;
        state.swr_in_flight = false;
    }

    pub(crate) async fn get_or_load(
        &self,
        load: impl Future<Output = Result<T, DomainError>> + Send + 'static,
    ) -> Result<(T, bool), DomainError> {
        if self.ttl.is_zero() {
            return load.await.map(|value| (value, false));
        }

        let (cell, generation) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = state.entry.as_ref() {
                let elapsed = entry.completed.elapsed();
                if elapsed < self.ttl {
                    return Ok((entry.value.clone(), true));
                }
                if elapsed < self.ttl.saturating_add(self.swr_window) {
                    let stale = entry.value.clone();
                    if !state.swr_in_flight {
                        state.swr_in_flight = true;
                        let generation = state.generation;
                        let state_arc = Arc::clone(&self.state);
                        drop(state);
                        tokio::spawn(async move {
                            let mut reset = SwrResetGuard {
                                state: Arc::clone(&state_arc),
                                generation,
                                completed: false,
                            };
                            let result = load.await;
                            let mut state = state_arc
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if state.generation == generation {
                                state.swr_in_flight = false;
                                if let Ok(fresh) = result {
                                    state.entry = Some(TtlCacheEntry {
                                        completed: Instant::now(),
                                        value: fresh,
                                    });
                                }
                            }
                            reset.completed = true;
                        });
                    }
                    return Ok((stale, true));
                }
                state.entry = None;
            }
            let generation = state.generation;
            let cell = state
                .flight
                .as_ref()
                .and_then(Weak::upgrade)
                .unwrap_or_else(|| {
                    let fresh = Arc::new(tokio::sync::OnceCell::new());
                    state.flight = Some(Arc::downgrade(&fresh));
                    fresh
                });
            (cell, generation)
        };

        let guard = TtlFlightGuard {
            state: &self.state,
            cell,
        };
        let mut hit = true;
        let result =
            guard
                .cell
                .get_or_init(|| async {
                    hit = false;
                    let value = load.await;
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if state.generation == generation {
                        if state.flight.as_ref().is_some_and(|weak| {
                            std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&guard.cell))
                        }) {
                            state.flight = None;
                        }
                        if let Ok(ref fresh) = value {
                            state.entry = Some(TtlCacheEntry {
                                completed: Instant::now(),
                                value: fresh.clone(),
                            });
                            state.swr_in_flight = false;
                        }
                    }
                    value
                })
                .await
                .clone();
        result.map(|value| (value, hit))
    }
}

/// One anonymous public view. Concurrent readers share a single in-progress load,
/// and expired entries inside the bounded SWR window serve stale while refreshing
/// asynchronously in the background.
pub(crate) struct SnapshotCache {
    pub(crate) ttl: Duration,
    inner: TtlCache<LiveResponse>,
}

impl SnapshotCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: TtlCache::new(ttl),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_swr_window(ttl: Duration, swr_window: Duration) -> Self {
        Self {
            ttl,
            inner: TtlCache::with_swr_window(ttl, swr_window),
        }
    }

    pub(crate) fn invalidate(&self) {
        self.inner.invalidate();
    }

    /// The generation counter is fenced across invalidations so a late loader
    /// or background SWR refresh can never overwrite a newer generation.
    pub(crate) async fn get_or_load(
        &self,
        load: impl Future<Output = Result<LiveSnapshot, DomainError>> + Send + 'static,
    ) -> Result<(LiveResponse, bool), DomainError> {
        if self.ttl.is_zero() {
            return load.await.map(|snapshot| (snapshot.into(), false));
        }
        self.inner
            .get_or_load(async move {
                let snapshot = load.await?;
                encode_shared_live(snapshot).await
            })
            .await
    }
}

const MAX_LEADERBOARD_ENTRIES: usize = 4;
const MAX_LEADERBOARD_LOADS: usize = 4;

#[derive(Default)]
struct BoardState {
    generation: u64,
    completed: VecDeque<(LeaderboardRevision, TtlCacheEntry<Arc<Value>>)>,
}

/// Eviction only affects completed boards. Join the flight before waiting for
/// capacity so even a queued revision has a single loader.
pub(crate) struct LeaderboardCache {
    pub(crate) ttl: Duration,
    state: Mutex<BoardState>,
    flights: InFlightCoalescer<(u64, LeaderboardRevision), Arc<Value>>,
    capacity: tokio::sync::Semaphore,
}

impl LeaderboardCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::default(),
            flights: InFlightCoalescer::default(),
            capacity: tokio::sync::Semaphore::new(MAX_LEADERBOARD_LOADS),
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // New readers cannot join old flights, and late loads cannot refill.
        state.generation = state.generation.wrapping_add(1);
        state.completed.clear();
    }

    pub(crate) async fn get_or_load(
        &self,
        revision: Option<LeaderboardRevision>,
        load: impl Future<Output = Result<Value, DomainError>>,
    ) -> Result<(Value, bool), DomainError> {
        let Some(key) = revision.filter(|_| !self.ttl.is_zero()) else {
            return load.await.map(|value| (value, false));
        };
        let generation = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        let mut hit = true;
        let (value, _) = self
            .flights
            .get_or_load((generation, key.clone()), async {
                {
                    let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some((_, entry)) = state
                        .completed
                        .iter()
                        .find(|(k, entry)| *k == key && entry.completed.elapsed() < self.ttl)
                    {
                        return Ok(Arc::clone(&entry.value));
                    }
                }
                let _permit = self
                    .capacity
                    .acquire()
                    .await
                    .expect("leaderboard semaphore stays open");
                hit = false;
                let value = Arc::new(load.await?);
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.generation == generation {
                    state
                        .completed
                        .retain(|(_, entry)| entry.completed.elapsed() < self.ttl);
                    if state.completed.len() == MAX_LEADERBOARD_ENTRIES {
                        state.completed.pop_front();
                    }
                    state.completed.push_back((
                        key,
                        TtlCacheEntry {
                            completed: Instant::now(),
                            value: Arc::clone(&value),
                        },
                    ));
                }
                Ok(value)
            })
            .await?;
        Ok((Arc::unwrap_or_clone(value), hit))
    }
}

/// Bounded ring of recent `(tier_digest, member_override_keys)` pairs so
/// authenticated singleflight coalescing can safely distinguish members with
/// personal tier overrides from members that share the global tier rules.
///
/// Fail-closed: if a `TierSnapshot` has `member_count > 0` and its digest is
/// not present in the index, callers are treated as having personal overrides
/// so no personal tier rule can ever leak across members.
#[derive(Default)]
pub(crate) struct MemberOverrideIndex {
    recent: RwLock<Vec<(String, Arc<BTreeSet<String>>)>>,
}

const MAX_TRACKED_TIER_DIGESTS: usize = 4;

impl MemberOverrideIndex {
    pub(crate) fn new(digest: String, members: BTreeSet<String>) -> Self {
        let index = Self::default();
        index.record(digest, members);
        index
    }

    pub(crate) fn record(&self, digest: String, members: BTreeSet<String>) {
        let mut recent = self.recent.write().expect("member override index");
        let members = Arc::new(members);
        if let Some(entry) = recent.iter_mut().find(|(d, _)| *d == digest) {
            entry.1 = members;
            return;
        }
        recent.push((digest, members));
        if recent.len() > MAX_TRACKED_TIER_DIGESTS {
            recent.remove(0);
        }
    }

    pub(crate) fn has_personal_override(
        &self,
        tier_snapshot: &TierSnapshot,
        member_id: &str,
    ) -> bool {
        if tier_snapshot.member_count == 0 {
            return false;
        }
        let recent = self.recent.read().expect("member override index");
        match recent
            .iter()
            .rev()
            .find(|(d, _)| *d == tier_snapshot.digest)
        {
            Some((_, members)) => members.contains(member_id),
            // Fail closed if the active tier digest has member overrides we do not know about.
            None => true,
        }
    }
}

/// Privacy partition for authenticated `/api/cluster/live` singleflight loads.
///
/// Mirrors the exact caller-dependent projection in `pm-service/src/live`:
/// `public_effective = public || auth.verifier_only()`, and on private views
/// `presence.rs` evaluates personal tier overrides only for `window.admin` or
/// `window.viewer_member == Some(member)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PrivateScope {
    /// Authenticated caller viewing the redacted public snapshot (`public || verifier_only`).
    Public,
    /// Host admin or named admin (sees all members' personal tier overrides).
    Admin,
    /// Non-admin member with a personal tier override (or fail-closed untracked digest).
    PersonalMember(String),
    /// Non-admin member without personal tier overrides in the active tier snapshot.
    SharedMember,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LiveCoalesceKey {
    pub(crate) sections_index: u8,
    pub(crate) tier_digest: String,
    pub(crate) scope: PrivateScope,
    pub(crate) online_window_bits: u64,
    pub(crate) host_started_bits: Option<u64>,
}

struct Flight<V> {
    cell: tokio::sync::OnceCell<Result<V, DomainError>>,
    detached: AtomicBool,
}

impl<V> Flight<V> {
    fn new() -> Self {
        Self {
            cell: tokio::sync::OnceCell::new(),
            detached: AtomicBool::new(false),
        }
    }
}

struct FlightGuard<'a, K: Eq + Hash, V> {
    flights: &'a Mutex<HashMap<K, Weak<Flight<V>>>>,
    key: K,
    flight: Arc<Flight<V>>,
}

impl<K: Eq + Hash, V> Drop for FlightGuard<'_, K, V> {
    fn drop(&mut self) {
        if self.flight.detached.load(Ordering::Acquire) {
            return;
        }
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Remove the map entry once the flight has a result OR this guard is
        // the final strong holder (meaning every waiter was cancelled/dropped).
        // Checking `strong_count == 1` inside the mutex guarantees no new
        // waiter can upgrade the `Weak` concurrently.
        if self.flight.cell.initialized() || Arc::strong_count(&self.flight) == 1 {
            if flights
                .get(&self.key)
                .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&self.flight)))
            {
                flights.remove(&self.key);
            }
            self.flight.detached.store(true, Ordering::Release);
        }
    }
}

const MAX_PRIVATE_LIVE_CACHE_ENTRIES: usize = 64;

struct PrivateCachedEntry {
    completed: Instant,
    response: LiveResponse,
    swr_in_flight: bool,
}

#[derive(Default)]
struct PrivateCacheState {
    generation: u64,
    cached: HashMap<LiveCoalesceKey, PrivateCachedEntry>,
}

struct PrivateSwrResetGuard {
    state: Arc<Mutex<PrivateCacheState>>,
    generation: u64,
    key: LiveCoalesceKey,
    completed: bool,
}

impl Drop for PrivateSwrResetGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.generation == self.generation {
            if let Some(entry) = state.cached.get_mut(&self.key) {
                entry.swr_in_flight = false;
            }
        }
    }
}

/// Singleflight coalescer with optional short TTL + bounded SWR caching for
/// authenticated `/api/cluster/live`, strictly partitioned by [`LiveCoalesceKey`].
#[derive(Default)]
pub(crate) struct InFlightLiveCoalescer {
    pub(crate) ttl: Duration,
    swr_window: Duration,
    flights: Mutex<HashMap<LiveCoalesceKey, Weak<Flight<LiveResponse>>>>,
    state: Arc<Mutex<PrivateCacheState>>,
}

impl InFlightLiveCoalescer {
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self::with_ttl_and_swr(ttl, swr_window_for(ttl))
    }

    pub(crate) fn with_ttl_and_swr(ttl: Duration, swr_window: Duration) -> Self {
        let swr_window = if ttl.is_zero() {
            Duration::ZERO
        } else {
            swr_window
        };
        Self {
            ttl,
            swr_window,
            flights: Mutex::new(HashMap::new()),
            state: Arc::new(Mutex::new(PrivateCacheState::default())),
        }
    }

    pub(crate) fn invalidate(&self) {
        self.flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.cached.clear();
    }

    fn detach_if_same(&self, key: &LiveCoalesceKey, flight: &Arc<Flight<LiveResponse>>) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights
            .get(key)
            .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(flight)))
        {
            flights.remove(key);
        }
        flight.detached.store(true, Ordering::Release);
    }

    fn insert_cached(
        state: &mut PrivateCacheState,
        key: LiveCoalesceKey,
        response: LiveResponse,
        max_age: Duration,
    ) {
        if state.cached.len() >= MAX_PRIVATE_LIVE_CACHE_ENTRIES && !state.cached.contains_key(&key)
        {
            state
                .cached
                .retain(|_, entry| entry.completed.elapsed() < max_age);
            if state.cached.len() >= MAX_PRIVATE_LIVE_CACHE_ENTRIES {
                if let Some(oldest) = state
                    .cached
                    .iter()
                    .min_by_key(|(_, entry)| entry.completed)
                    .map(|(k, _)| k.clone())
                {
                    state.cached.remove(&oldest);
                }
            }
        }
        state.cached.insert(
            key,
            PrivateCachedEntry {
                completed: Instant::now(),
                response,
                swr_in_flight: false,
            },
        );
    }

    pub(crate) async fn get_or_load(
        &self,
        key: LiveCoalesceKey,
        load: impl Future<Output = Result<LiveSnapshot, DomainError>> + Send + 'static,
    ) -> Result<(LiveResponse, bool), DomainError> {
        let max_age = self.ttl.saturating_add(self.swr_window);
        let generation = if !self.ttl.is_zero() {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = state.cached.get_mut(&key) {
                let elapsed = entry.completed.elapsed();
                if elapsed < self.ttl {
                    return Ok((entry.response.clone(), true));
                }
                if elapsed < max_age {
                    let stale = entry.response.clone();
                    if !entry.swr_in_flight {
                        entry.swr_in_flight = true;
                        let generation = state.generation;
                        let state_arc = Arc::clone(&self.state);
                        let key_clone = key.clone();
                        drop(state);
                        tokio::spawn(async move {
                            let mut reset = PrivateSwrResetGuard {
                                state: Arc::clone(&state_arc),
                                generation,
                                key: key_clone.clone(),
                                completed: false,
                            };
                            let value = match load.await {
                                Ok(snapshot) => encode_shared_live(snapshot).await,
                                Err(err) => Err(err),
                            };
                            let mut state = state_arc
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if state.generation == generation {
                                match value {
                                    Ok(fresh) => {
                                        Self::insert_cached(&mut state, key_clone, fresh, max_age);
                                    }
                                    Err(_) => {
                                        if let Some(entry) = state.cached.get_mut(&key_clone) {
                                            entry.swr_in_flight = false;
                                        }
                                    }
                                }
                            }
                            reset.completed = true;
                        });
                    }
                    return Ok((stale, true));
                }
                state.cached.remove(&key);
            }
            state.generation
        } else {
            0
        };

        let flight = {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = flights.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(Flight::new());
                flights.insert(key.clone(), Arc::downgrade(&fresh));
                fresh
            }
        };
        let guard = FlightGuard {
            flights: &self.flights,
            key,
            flight,
        };
        let mut hit = true;
        let result = guard
            .flight
            .cell
            .get_or_init(|| async {
                hit = false;
                let value = match load.await {
                    Ok(snapshot) => encode_shared_live(snapshot).await,
                    Err(err) => Err(err),
                };
                if !self.ttl.is_zero() {
                    if let Ok(ref response) = value {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if state.generation == generation {
                            Self::insert_cached(
                                &mut state,
                                guard.key.clone(),
                                response.clone(),
                                max_age,
                            );
                        }
                    }
                }
                self.detach_if_same(&guard.key, &guard.flight);
                value
            })
            .await
            .clone();
        result.map(|snapshot| (snapshot, hit))
    }

    #[cfg(test)]
    pub(crate) fn in_flight_len(&self) -> usize {
        self.flights.lock().expect("live singleflight").len()
    }
}

/// Key for zero-TTL in-flight singleflight coalescing of `GET /api/tasks`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TasksCoalesceKey {
    pub(crate) managed_member: Option<String>,
    pub(crate) ready_only: bool,
}

/// Key for zero-TTL in-flight singleflight coalescing of `GET /api/dispatch/queue`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DispatchCoalesceKey {
    pub(crate) tier_digest: String,
    pub(crate) personal_member: Option<String>,
    pub(crate) backend: String,
    pub(crate) model_family: String,
    pub(crate) model_id: String,
    pub(crate) required_tags: Vec<String>,
    pub(crate) limit: i64,
    pub(crate) ready_only: bool,
    pub(crate) task_ids: Option<Vec<String>>,
    pub(crate) exclude_task_ids: Vec<String>,
    pub(crate) preferred_task_id: Option<String>,
}

/// Zero-TTL in-flight singleflight coalescer for read projections that require
/// zero staleness on sequential requests while deduplicating concurrent bursts.
pub(crate) struct InFlightCoalescer<K, V> {
    flights: Mutex<HashMap<K, Weak<Flight<V>>>>,
}

impl<K, V> Default for InFlightCoalescer<K, V> {
    fn default() -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Clone + Eq + Hash, V: Clone> InFlightCoalescer<K, V> {
    pub(crate) fn invalidate(&self) {
        self.flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn detach_if_same(&self, key: &K, flight: &Arc<Flight<V>>) {
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if flights
            .get(key)
            .is_some_and(|weak| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(flight)))
        {
            flights.remove(key);
        }
        flight.detached.store(true, Ordering::Release);
    }

    pub(crate) async fn get_or_load(
        &self,
        key: K,
        load: impl Future<Output = Result<V, DomainError>>,
    ) -> Result<(V, bool), DomainError> {
        let flight = {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = flights.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(Flight::new());
                flights.insert(key.clone(), Arc::downgrade(&fresh));
                fresh
            }
        };
        let guard = FlightGuard {
            flights: &self.flights,
            key,
            flight,
        };
        let mut hit = true;
        let result = guard
            .flight
            .cell
            .get_or_init(|| async {
                hit = false;
                let value = load.await;
                self.detach_if_same(&guard.key, &guard.flight);
                value
            })
            .await
            .clone();
        result.map(|value| (value, hit))
    }

    #[cfg(test)]
    pub(crate) fn in_flight_len(&self) -> usize {
        self.flights.lock().expect("in-flight coalescer").len()
    }
}
