use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use pm_domain::DomainError;

use super::{Flight, FlightGuard};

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
