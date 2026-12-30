//! Public TTL + bounded SWR snapshot caches and authenticated singleflight
//! coalescers for `/api/cluster/live`, `/api/leaderboard`, `/api/tasks`, and
//! `/api/dispatch/queue` (#890).

mod coalesce;
mod private;
mod public;

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use pm_domain::DomainError;
use pm_router::LiveResponse;
use pm_service::live::{LiveSections, LiveSnapshot};

pub(crate) use coalesce::{DispatchCoalesceKey, InFlightCoalescer, TasksCoalesceKey};
pub(crate) use private::{
    InFlightLiveCoalescer, LiveCoalesceKey, MemberOverrideIndex, PrivateScope,
};
pub(crate) use public::{LeaderboardCache, SnapshotCache, TtlCache};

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
