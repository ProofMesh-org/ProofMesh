use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a probed `host_maintenance` value may be reused by the gate (#806).
const MAINTENANCE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Short-TTL process cache for the persisted `host_maintenance` switch.
///
/// A `generation` counter separates authoritative writes (admin toggle) from
/// in-flight database probes: a probe that started before an admin write can
/// never overwrite the newer value or refresh its TTL (#806 review). Probe
/// failures keep a previously confirmed `enabled=true` in force so a database
/// outage during an emergency stop never reopens the station.
#[derive(Debug)]
pub(crate) struct MaintenanceGate {
    ttl: Duration,
    state: Mutex<GateState>,
    /// Coalesces concurrent cache-miss probes: only the holder queries the
    /// database; waiters re-check the cache after acquiring it (#806 review).
    refresh: tokio::sync::Mutex<()>,
}

#[derive(Debug, Default)]
struct GateState {
    entry: Option<(bool, Instant)>,
    retry_after: Option<Instant>,
    generation: u64,
}

impl Default for MaintenanceGate {
    fn default() -> Self {
        Self::new()
    }
}

impl MaintenanceGate {
    pub(crate) fn new() -> Self {
        Self::with_ttl(MAINTENANCE_CACHE_TTL)
    }

    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            state: Mutex::new(GateState::default()),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    /// Serializes database refreshes for concurrent cache misses.
    pub(crate) async fn refresh_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.refresh.lock().await
    }

    /// Upper bound for a maintenance probe regardless of the route's handler
    /// timeout, preventing a stalled DB query from head-of-line blocking the
    /// process behind `refresh`.
    pub(crate) const PROBE_LIMIT: Duration = Duration::from_secs(2);

    /// Short negative backoff after a failed probe when `enabled=true` was not
    /// confirmed, preventing request stampedes against an unavailable database.
    const FAILURE_BACKOFF: Duration = Duration::from_millis(250);

    /// Fresh cached value, if within the TTL (or active negative backoff).
    pub(crate) fn cached(&self) -> Option<bool> {
        let guard = self.state.lock().ok()?;
        if let Some((enabled, at)) = guard.entry {
            if at.elapsed() < self.ttl {
                return Some(enabled);
            }
        }
        if guard
            .retry_after
            .is_some_and(|until| Instant::now() < until)
        {
            return Some(guard.entry.map(|(value, _)| value).unwrap_or(false));
        }
        None
    }

    /// Last confirmed value without mutating cache timestamps (used when a
    /// waiter runs out of request budget before acquiring the refresh lock).
    pub(crate) fn fallback_value(&self) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.entry.map(|(value, _)| value))
            .unwrap_or(false)
    }

    /// Generation token captured before starting a database probe.
    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().map(|guard| guard.generation).unwrap_or(0)
    }

    /// Authoritative write (admin toggle): bump the generation and refresh.
    pub(crate) fn store(&self, enabled: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.generation = guard.generation.wrapping_add(1);
            guard.entry = Some((enabled, Instant::now()));
            guard.retry_after = None;
        }
    }

    /// Record a probe result only if no authoritative write happened since
    /// `generation`. Returns the value the gate must use now; a stale probe
    /// gets the current entry (or its own result when the cache is empty).
    pub(crate) fn store_probe(&self, generation: u64, enabled: bool) -> bool {
        match self.state.lock() {
            Ok(mut guard) => {
                if guard.generation == generation {
                    guard.entry = Some((enabled, Instant::now()));
                    guard.retry_after = None;
                    enabled
                } else {
                    guard.entry.map(|(value, _)| value).unwrap_or(enabled)
                }
            }
            Err(_) => enabled,
        }
    }

    /// A probe failed. A previously confirmed `enabled=true` stays in force
    /// (TTL refreshed so the next probe is bounded) until a successful read
    /// reports `false` or an admin toggles it explicitly. Otherwise, install a
    /// short negative backoff so failing DB probes do not stampede.
    pub(crate) fn probe_failed(&self, generation: u64) -> Option<bool> {
        if let Ok(mut guard) = self.state.lock() {
            if guard.generation != generation {
                return guard.entry.map(|(value, _)| value);
            }
            if let Some((true, _)) = guard.entry {
                guard.entry = Some((true, Instant::now()));
                guard.retry_after = None;
                return Some(true);
            }
            let backoff = self.ttl.min(Self::FAILURE_BACKOFF);
            if !backoff.is_zero() {
                guard.retry_after = Some(Instant::now() + backoff);
            }
            return guard.entry.map(|(value, _)| value);
        }
        None
    }
}

fn is_valid_route_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

fn is_dispatch_guard_force_release_path(path: &str) -> bool {
    let mut parts = path.split('/');
    matches!(
        (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ),
        (
            Some(""),
            Some("api"),
            Some("v4"),
            Some("projects"),
            Some(project),
            Some("work"),
            Some(work),
            Some("dispatch-guard"),
            Some("force-release"),
            None,
        ) if is_valid_route_segment(project) && is_valid_route_segment(work)
    )
}

/// Requests that stay reachable while `host_maintenance` is enabled so an
/// administrator can turn the switch back off, verifier negative-canary
/// quarantines still demote compromised PATs, and host admins can force-release
/// a stuck v4 project dispatch guard. Everything else — including `/mcp`,
/// `/api/*` and `/api/health` — returns 503 `host_maintenance`.
pub(super) fn maintenance_exempt(method: &str, path: &str) -> bool {
    method == "POST"
        && (path == "/api/admin/maintenance"
            || path == "/internal/verifiers/quarantine"
            || is_dispatch_guard_force_release_path(path))
}
