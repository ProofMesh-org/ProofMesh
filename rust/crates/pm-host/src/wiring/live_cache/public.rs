use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use pm_domain::DomainError;
use pm_router::LiveResponse;
use pm_service::live::{LeaderboardRevision, LiveSnapshot};
use serde_json::Value;

use super::{encode_shared_live, swr_window_for, InFlightCoalescer};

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
