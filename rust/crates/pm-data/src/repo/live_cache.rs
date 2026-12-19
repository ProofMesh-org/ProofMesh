//! Retain only dashboard projections for one snapshot per repository. Both
//! metadata and misses must be read in the caller's REPEATABLE READ transaction.
//! No guard is held across async work. A late reader can evict a newer snapshot,
//! but a hit always needs the version observed by the current transaction.
use super::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod nodes;
mod workers;

#[derive(Debug, Default)]
pub(super) struct LiveCache {
    lines: Mutex<Arc<Snapshot<usize>>>,
    inventories: Mutex<Arc<Snapshot<workers::Inventory>>>,
}

type Snapshot<T> = HashMap<String, Arc<Entry<T>>>;

#[derive(Debug)]
struct Entry<T> {
    version: String,
    created: Instant,
    value: T,
}

impl<T> Entry<T> {
    fn new(version: String, value: T) -> Arc<Self> {
        Arc::new(Self {
            version,
            created: Instant::now(),
            value,
        })
    }

    // Physical tuple versions are strictly short-lived, repository-local
    // hints. Never treat them as permanent identities across reconnects to
    // other databases or PostgreSQL transaction ID wraparound.
    fn matches(&self, observed: &str) -> bool {
        self.version == observed && self.created.elapsed() < Duration::from_secs(600)
    }
}

fn current<T>(cache: &Mutex<Arc<Snapshot<T>>>) -> Arc<Snapshot<T>> {
    cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn replace<T>(cache: &Mutex<Arc<Snapshot<T>>>, next: Snapshot<T>) {
    let mut previous = Arc::new(next);
    std::mem::swap(
        &mut previous,
        &mut *cache.lock().unwrap_or_else(|e| e.into_inner()),
    );
}
