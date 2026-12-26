//! Public TTL snapshot cache and zero-staleness authenticated singleflight
//! coalescing for `/api/cluster/live` (#890).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use pm_domain::DomainError;
use pm_router::LiveResponse;
use pm_service::live::{LiveSections, LiveSnapshot, TierSnapshot};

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

/// One anonymous public view. Concurrent readers share a single in-progress load.
pub(crate) struct SnapshotCache {
    pub(crate) ttl: Duration,
    slot: Mutex<Arc<tokio::sync::OnceCell<SnapshotLoad>>>,
}

struct SnapshotLoad {
    completed: Instant,
    value: Result<LiveResponse, DomainError>,
}

impl SnapshotCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            slot: Default::default(),
        }
    }

    pub(crate) fn invalidate(&self) {
        *self.slot.lock().expect("live cache") = Arc::default();
    }

    /// The generation pointer is only held while picking the cell. An old
    /// reader cannot publish into a newer generation, even if it resumes late.
    /// A cancelled initializer leaves the cell available for another waiter.
    pub(crate) async fn get_or_load(
        &self,
        load: impl Future<Output = Result<LiveSnapshot, DomainError>>,
    ) -> Result<(LiveResponse, bool), DomainError> {
        if self.ttl.is_zero() {
            return load.await.map(|snapshot| (snapshot.into(), false));
        }
        let cell = {
            let mut slot = self.slot.lock().expect("live cache");
            if slot.get().is_some_and(|cached| {
                cached.value.is_err() || cached.completed.elapsed() >= self.ttl
            }) {
                *slot = Arc::default();
            }
            Arc::clone(&slot)
        };
        let mut hit = true;
        let cached = cell
            .get_or_init(|| async {
                hit = false;
                let value = load.await.and_then(LiveResponse::shared);
                SnapshotLoad {
                    completed: Instant::now(),
                    value,
                }
            })
            .await;
        cached.value.clone().map(|snapshot| (snapshot, hit))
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

struct Flight {
    cell: tokio::sync::OnceCell<Result<LiveResponse, DomainError>>,
    detached: AtomicBool,
}

impl Flight {
    fn new() -> Self {
        Self {
            cell: tokio::sync::OnceCell::new(),
            detached: AtomicBool::new(false),
        }
    }
}

struct FlightGuard<'a> {
    flights: &'a Mutex<HashMap<LiveCoalesceKey, Weak<Flight>>>,
    key: LiveCoalesceKey,
    flight: Arc<Flight>,
}

impl Drop for FlightGuard<'_> {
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

/// Singleflight coalescer with optional short TTL caching for authenticated
/// `/api/cluster/live`, strictly partitioned by [`LiveCoalesceKey`].
#[derive(Default)]
pub(crate) struct InFlightLiveCoalescer {
    ttl: Duration,
    flights: Mutex<HashMap<LiveCoalesceKey, Weak<Flight>>>,
    cached: Mutex<HashMap<LiveCoalesceKey, (Instant, LiveResponse)>>,
}

impl InFlightLiveCoalescer {
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            flights: Mutex::new(HashMap::new()),
            cached: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn invalidate(&self) {
        self.flights.lock().expect("live singleflight").clear();
        self.cached.lock().expect("live private cache").clear();
    }

    fn detach_if_same(&self, key: &LiveCoalesceKey, flight: &Arc<Flight>) {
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
        key: LiveCoalesceKey,
        load: impl Future<Output = Result<LiveSnapshot, DomainError>>,
    ) -> Result<(LiveResponse, bool), DomainError> {
        if !self.ttl.is_zero() {
            let mut cached = self
                .cached
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((completed, response)) = cached.get(&key) {
                if completed.elapsed() < self.ttl {
                    return Ok((response.clone(), true));
                }
                cached.remove(&key);
            }
        }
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
                let value = load.await.and_then(LiveResponse::shared);
                if !self.ttl.is_zero() {
                    if let Ok(ref response) = value {
                        let mut cached = self
                            .cached
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if cached.len() >= MAX_PRIVATE_LIVE_CACHE_ENTRIES
                            && !cached.contains_key(&guard.key)
                        {
                            let ttl = self.ttl;
                            cached.retain(|_, (ts, _)| ts.elapsed() < ttl);
                            if cached.len() >= MAX_PRIVATE_LIVE_CACHE_ENTRIES {
                                if let Some(oldest) = cached
                                    .iter()
                                    .min_by_key(|(_, (ts, _))| *ts)
                                    .map(|(k, _)| k.clone())
                                {
                                    cached.remove(&oldest);
                                }
                            }
                        }
                        cached.insert(guard.key.clone(), (Instant::now(), response.clone()));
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
