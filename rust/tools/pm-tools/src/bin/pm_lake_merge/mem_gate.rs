//! Memory-aware concurrency gate for `pm-lake-merge`.
//!
//! Prevents `--jobs N` from stampeding multiple full-Mathlib Lean 4 processes
//! onto a host or cgroup that does not have enough free RAM (where each full
//! Mathlib process can consume 6–8 GiB RSS).
//!
//! Guarantees:
//! - Never deadlocks: when `active == 0`, at least one module is always
//!   admitted regardless of current memory pressure.
//! - Avoids Linux cgroup v2 page-cache self-lock (subtracting reclaimable
//!   `inactive_file` from `memory.current`, matching kernel `MemAvailable`).
//! - Accounts for recently spawned Lean processes whose Mathlib RSS has not
//!   yet materialized in `/proc/meminfo` (anti-stampede warmup reservation).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Opaque token identifying a single active Lean compilation's warmup
/// reservation inside [`MemoryGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchToken(u64);

/// Default minimum free RAM headroom (MiB) required before admitting an
/// additional concurrent Lean compilation (matches `ProofMesh-Verifier#35`).
pub const DEFAULT_MIN_FREE_MEMORY_MB: u64 = 3072;

/// Cap for per-slot warmup reservation so high `--memory-mb` ceilings (e.g.
/// 16 GiB) do not over-throttle hosts when actual typical RSS is ~6 GiB.
const MAX_DEFAULT_SLOT_RESERVE_MB: u64 = 6144;

const DEFAULT_WARMUP_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy)]
pub struct MemoryGateConfig {
    /// Minimum free memory headroom (MiB) to preserve when launching extra
    /// concurrent jobs (`active >= 1`). `0` disables memory gating.
    pub min_free_mb: u64,
    /// Estimated RAM footprint (MiB) reserved per additional/warming Lean job.
    pub slot_reserve_mb: u64,
    /// Duration after spawning a Lean child during which its expected RSS is
    /// still treated as unmaterialized reservation.
    pub warmup_window: Duration,
}

impl MemoryGateConfig {
    pub fn from_limits(min_free_mb: u64, memory_mb: u32) -> Self {
        let slot_reserve_mb = u64::from(memory_mb).clamp(512, MAX_DEFAULT_SLOT_RESERVE_MB);
        Self {
            min_free_mb,
            slot_reserve_mb,
            warmup_window: DEFAULT_WARMUP_WINDOW,
        }
    }
}

pub trait MemoryProbe: Send + Sync {
    fn available_mb(&self) -> Option<u64>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMemoryProbe;

impl MemoryProbe for SystemMemoryProbe {
    #[cfg(target_os = "linux")]
    fn available_mb(&self) -> Option<u64> {
        let proc_avail = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| parse_proc_meminfo_available_mb(&s));
        let cgroup_avail = read_cgroup_v2_available_mb();
        match (proc_avail, cgroup_avail) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn available_mb(&self) -> Option<u64> {
        None
    }
}

#[cfg(target_os = "linux")]
fn read_cgroup_v2_available_mb() -> Option<u64> {
    let max = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok()?;
    let current = std::fs::read_to_string("/sys/fs/cgroup/memory.current").ok()?;
    let stat = std::fs::read_to_string("/sys/fs/cgroup/memory.stat").unwrap_or_default();
    parse_cgroup_v2_available_mb(&max, &current, &stat)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_meminfo_available_mb(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb / 1024);
        }
    }
    None
}

/// Computes available memory in MiB for a Linux cgroup v2 container,
/// subtracting reclaimable `inactive_file` page cache from `memory.current`
/// so clean `.olean` page cache never causes permanent self-throttling.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_cgroup_v2_available_mb(
    max_raw: &str,
    current_raw: &str,
    stat_raw: &str,
) -> Option<u64> {
    let max_trimmed = max_raw.trim();
    if max_trimmed == "max" {
        return None;
    }
    let max_bytes = max_trimmed.parse::<u64>().ok()?;
    let current_bytes = current_raw.trim().parse::<u64>().ok()?;
    let mut inactive_file: u64 = 0;
    for line in stat_raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("inactive_file") {
            if let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) {
                inactive_file = val;
            }
            break;
        }
    }
    let working_set = current_bytes.saturating_sub(inactive_file);
    Some(max_bytes.saturating_sub(working_set) / (1024 * 1024))
}

#[derive(Debug)]
pub struct MemoryGate<P: MemoryProbe = SystemMemoryProbe> {
    config: MemoryGateConfig,
    probe: P,
    next_token: u64,
    active_warmups: BTreeMap<u64, Instant>,
}

impl<P: MemoryProbe> MemoryGate<P> {
    pub fn new(config: MemoryGateConfig, probe: P) -> Self {
        Self {
            config,
            probe,
            next_token: 1,
            active_warmups: BTreeMap::new(),
        }
    }

    fn prune_warmup(&mut self, now: Instant) {
        let window = self.config.warmup_window;
        self.active_warmups
            .retain(|_, started| now.saturating_duration_since(*started) < window);
    }

    /// Returns `true` if another Lean compilation can safely start given the
    /// current number of active compilations.
    pub fn can_admit(&mut self, active: usize, now: Instant) -> bool {
        // Always allow at least 1 compilation so the DAG never deadlocks.
        if active == 0 || self.config.min_free_mb == 0 {
            return true;
        }
        self.prune_warmup(now);
        let Some(avail_mb) = self.probe.available_mb() else {
            return true;
        };
        let warming = self.active_warmups.len().min(active) as u64;
        let projected_avail =
            avail_mb.saturating_sub(warming.saturating_mul(self.config.slot_reserve_mb));
        let needed = self
            .config
            .min_free_mb
            .saturating_add(self.config.slot_reserve_mb);
        projected_avail >= needed
    }

    pub fn record_launch(&mut self, now: Instant) -> LaunchToken {
        let token = LaunchToken(self.next_token);
        self.next_token = self.next_token.wrapping_add(1);
        if self.config.min_free_mb == 0 {
            return token;
        }
        self.prune_warmup(now);
        self.active_warmups.insert(token.0, now);
        token
    }

    pub fn record_finish(&mut self, token: LaunchToken) {
        self.active_warmups.remove(&token.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct MockProbe(Arc<AtomicU64>);
    impl MemoryProbe for MockProbe {
        fn available_mb(&self) -> Option<u64> {
            Some(self.0.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn parses_proc_meminfo_and_cgroup_v2_excluding_inactive_file() {
        let meminfo = "MemTotal:       32768000 kB\nMemFree:         2048000 kB\nMemAvailable:   16384000 kB\n";
        assert_eq!(parse_proc_meminfo_available_mb(meminfo), Some(16000));

        // 16 GiB limit, 14 GiB current, 8 GiB reclaimable inactive_file -> 10 GiB available.
        let max = (16u64 * 1024 * 1024 * 1024).to_string();
        let cur = (14u64 * 1024 * 1024 * 1024).to_string();
        let stat = format!(
            "anon 6000000000\ninactive_file {}\n",
            8u64 * 1024 * 1024 * 1024
        );
        assert_eq!(parse_cgroup_v2_available_mb(&max, &cur, &stat), Some(10240));
        assert_eq!(parse_cgroup_v2_available_mb("max\n", &cur, &stat), None);
    }

    #[test]
    fn throttles_stampede_on_16gb_host_but_allows_full_parallelism_on_64gb_host() {
        let avail = Arc::new(AtomicU64::new(13 * 1024));
        let cfg = MemoryGateConfig::from_limits(3072, 8192);
        let mut gate = MemoryGate::new(cfg, MockProbe(Arc::clone(&avail)));
        let t0 = Instant::now();

        // First job always admitted (active == 0).
        assert!(gate.can_admit(0, t0));
        let tok1 = gate.record_launch(t0);

        // Immediately at t0, second job sees 13 GiB - 6 GiB warmup = 7 GiB < 9 GiB -> blocked!
        assert!(!gate.can_admit(1, t0));

        // Once job 1 finishes, active == 0 -> next job admitted immediately.
        gate.record_finish(tok1);
        assert!(gate.can_admit(0, t0));

        // On a 64 GiB host (60 GiB free), 4 concurrent launches succeed immediately.
        avail.store(60 * 1024, Ordering::SeqCst);
        let mut gate64 = MemoryGate::new(cfg, MockProbe(avail));
        for active in 0..4 {
            assert!(
                gate64.can_admit(active, t0),
                "slot {active} should be admitted"
            );
            let _ = gate64.record_launch(t0);
        }
    }

    #[test]
    fn finish_clears_only_own_warmup_reservation_across_completion_orders() {
        // Scenario 1: Task A ran past the 10s warmup window; Task B starts at t+12s
        // (pruning A's expired record); then A finishes at t+13s. A's exit must NOT
        // drop B's active warmup reservation!
        let avail = Arc::new(AtomicU64::new(10 * 1024));
        let cfg = MemoryGateConfig::from_limits(3072, 8192);
        let mut gate = MemoryGate::new(cfg, MockProbe(Arc::clone(&avail)));
        let t0 = Instant::now();

        assert!(gate.can_admit(0, t0));
        let tok_a = gate.record_launch(t0);

        let t1 = t0 + Duration::from_secs(12);
        // A's warmup has expired, 10 GiB >= 9 GiB -> B admitted.
        assert!(gate.can_admit(1, t1));
        let tok_b = gate.record_launch(t1);

        // A exits at t+13s, freeing memory up to 13 GiB, while B is still warming (1s old).
        let t2 = t0 + Duration::from_secs(13);
        avail.store(13 * 1024, Ordering::SeqCst);
        gate.record_finish(tok_a);
        // B's 6 GiB warmup reservation MUST remain: 13 GiB - 6 GiB = 7 GiB < 9 GiB -> blocked!
        assert!(
            !gate.can_admit(1, t2),
            "exiting expired task A must not clear warming task B's reservation"
        );

        // Once B's warmup window expires at t+22s, another job can be admitted.
        let t3 = t0 + Duration::from_secs(22);
        assert!(gate.can_admit(1, t3));
        gate.record_finish(tok_b);

        // Scenario 2: Out-of-order finish within the warmup window (A starts at t0,
        // B starts at t+1s, B finishes first at t+2s). A's warmup MUST remain intact.
        avail.store(20 * 1024, Ordering::SeqCst);
        let mut gate2 = MemoryGate::new(cfg, MockProbe(Arc::clone(&avail)));
        let tok_a2 = gate2.record_launch(t0);
        let t_b = t0 + Duration::from_secs(1);
        assert!(gate2.can_admit(1, t_b));
        let tok_b2 = gate2.record_launch(t_b);

        // B finishes first at t+2s while free RAM drops to 13 GiB.
        let t_b_done = t0 + Duration::from_secs(2);
        avail.store(13 * 1024, Ordering::SeqCst);
        gate2.record_finish(tok_b2);
        // A is still warming -> 13 GiB - 6 GiB = 7 GiB < 9 GiB -> blocked!
        assert!(
            !gate2.can_admit(1, t_b_done),
            "out-of-order exit of B must not clear still-warming task A"
        );
        // Finishing A clears the last warmup reservation -> next job admitted if active=1.
        gate2.record_finish(tok_a2);
        assert!(gate2.can_admit(1, t_b_done));
    }

    #[test]
    fn never_deadlocks_when_active_is_zero_even_under_extreme_memory_pressure() {
        let avail = Arc::new(AtomicU64::new(512));
        let cfg = MemoryGateConfig::from_limits(3072, 8192);
        let mut gate = MemoryGate::new(cfg, MockProbe(avail));
        let now = Instant::now();
        assert!(gate.can_admit(0, now));
        assert!(!gate.can_admit(1, now));
    }
}
