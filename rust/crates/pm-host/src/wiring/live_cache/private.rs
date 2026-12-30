use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use pm_domain::DomainError;
use pm_router::LiveResponse;
use pm_service::live::{LiveSnapshot, TierSnapshot};

use super::{encode_shared_live, swr_window_for, Flight, FlightGuard};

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
