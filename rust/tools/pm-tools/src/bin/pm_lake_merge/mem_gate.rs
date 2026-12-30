//! Memory-aware concurrency gate for `pm-lake-merge`.
//!
//! Prevents `--jobs N` from stampeding multiple full-Mathlib Lean 4 processes
//! onto a host or cgroup that does not have enough free RAM (where each full
//! Mathlib process can consume 6–8 GiB RSS).
//!
//! Guarantees:
//! - Never deadlocks: when `active == 0`, at least one module is always
//!   admitted regardless of current memory pressure.
//! - Parses `/proc/self/cgroup` to enforce hierarchical cgroup v2 ancestor
//!   limits (`memory.max`, subtracting reclaimable `inactive_file`) as well as
//!   cgroup v1 (`memory.limit_in_bytes` / `hierarchical_memory_limit`,
//!   subtracting `total_inactive_file`), taking the minimum with `/proc/meminfo`
//!   `MemAvailable`.
//! - Accounts for both newly spawned Lean processes (anti-stampede warmup
//!   reservation) and steady-state active compilations (conservative floor so
//!   slow tactic/kernel peaks after warmup do not over-admit).

use std::collections::BTreeMap;
use std::path::Path;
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

/// Warmup window during which a freshly spawned Lean process's full Mathlib
/// RSS is treated as unmaterialized reservation.
const DEFAULT_WARMUP_WINDOW: Duration = Duration::from_secs(30);

/// Cgroup v1 sentinel threshold (`>= 1 << 60`) indicating "unlimited".
const CGROUP_V1_UNLIMITED_THRESHOLD: u64 = 1u64 << 60;

#[derive(Debug, Clone, Copy)]
pub struct MemoryGateConfig {
    /// Minimum free memory headroom (MiB) to preserve when launching extra
    /// concurrent jobs (`active >= 1`). `0` disables memory gating.
    pub min_free_mb: u64,
    /// Estimated RAM footprint (MiB) reserved per additional/warming Lean job.
    pub slot_reserve_mb: u64,
    /// Conservative steady-state headroom (MiB) retained per post-warmup active
    /// Lean job to cover late tactic/kernel RSS spikes (20–120s into a module).
    pub steady_state_reserve_mb: u64,
    /// Duration after spawning a Lean child during which its expected RSS is
    /// still treated as unmaterialized reservation.
    pub warmup_window: Duration,
}

impl MemoryGateConfig {
    pub fn from_limits(min_free_mb: u64, memory_mb: u32) -> Self {
        let slot_reserve_mb = u64::from(memory_mb).clamp(512, MAX_DEFAULT_SLOT_RESERVE_MB);
        let steady_state_reserve_mb = (slot_reserve_mb / 3).max(256);
        Self {
            min_free_mb,
            slot_reserve_mb,
            steady_state_reserve_mb,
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
        let cgroup_avail = read_cgroup_available_mb_from_fs(
            Path::new("/proc/self/cgroup"),
            Path::new("/sys/fs/cgroup"),
        );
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

/// Parses `/proc/self/cgroup` into `(v2_rel_subpath, v1_memory_rel_subpath)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_proc_self_cgroup(content: &str) -> (Option<String>, Option<String>) {
    let mut v2_path = None;
    let mut v1_mem_path = None;
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(hier) = parts.next() else { continue };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let Some(raw_path) = parts.next() else {
            continue;
        };
        let trimmed = raw_path.trim().trim_start_matches('/');
        if hier == "0" && controllers.is_empty() {
            v2_path = Some(trimmed.to_owned());
        } else if controllers.split(',').any(|c| c == "memory") {
            v1_mem_path = Some(trimmed.to_owned());
        }
    }
    (v2_path, v1_mem_path)
}

/// Computes available memory in MiB from hierarchical Linux cgroup v2 and/or
/// cgroup v1 files rooted at `cgroup_root` using `proc_cgroup_path`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn read_cgroup_available_mb_from_fs(
    proc_cgroup_path: &Path,
    cgroup_root: &Path,
) -> Option<u64> {
    let (v2_subpath, v1_subpath) = std::fs::read_to_string(proc_cgroup_path)
        .ok()
        .map(|s| parse_proc_self_cgroup(&s))
        .unwrap_or((None, None));

    let v2_avail = read_cgroup_v2_hierarchy_available_mb(cgroup_root, v2_subpath.as_deref());
    let v1_avail = read_cgroup_v1_available_mb(cgroup_root, v1_subpath.as_deref());

    match (v2_avail, v1_avail) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_cgroup_v2_hierarchy_available_mb(cgroup_root: &Path, subpath: Option<&str>) -> Option<u64> {
    let leaf = match subpath {
        Some(rel) if !rel.is_empty() => {
            let candidate = cgroup_root.join(rel);
            if candidate.is_dir() {
                candidate
            } else {
                cgroup_root.to_path_buf()
            }
        }
        _ => cgroup_root.to_path_buf(),
    };

    let mut min_avail: Option<u64> = None;
    let mut cur = Some(leaf.as_path());
    while let Some(dir) = cur {
        if let (Ok(max), Ok(current)) = (
            std::fs::read_to_string(dir.join("memory.max")),
            std::fs::read_to_string(dir.join("memory.current")),
        ) {
            let stat = std::fs::read_to_string(dir.join("memory.stat")).unwrap_or_default();
            if let Some(avail) = parse_cgroup_v2_available_mb(&max, &current, &stat) {
                min_avail = Some(min_avail.map_or(avail, |prev| prev.min(avail)));
            }
        }
        if dir == cgroup_root {
            break;
        }
        cur = dir.parent().filter(|p| p.starts_with(cgroup_root));
    }
    min_avail
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_cgroup_v1_available_mb(cgroup_root: &Path, subpath: Option<&str>) -> Option<u64> {
    let mem_root = cgroup_root.join("memory");
    if !mem_root.is_dir() {
        return None;
    }
    let leaf = match subpath {
        Some(rel) if !rel.is_empty() => {
            let candidate = mem_root.join(rel);
            if candidate.is_dir() {
                candidate
            } else {
                mem_root.clone()
            }
        }
        _ => mem_root.clone(),
    };
    let limit = std::fs::read_to_string(leaf.join("memory.limit_in_bytes")).ok()?;
    let usage = std::fs::read_to_string(leaf.join("memory.usage_in_bytes")).ok()?;
    let stat = std::fs::read_to_string(leaf.join("memory.stat")).unwrap_or_default();
    parse_cgroup_v1_available_mb(&limit, &usage, &stat)
}

/// Computes available memory in MiB for a Linux cgroup v2 directory,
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

/// Computes available memory in MiB for a Linux cgroup v1 memory controller,
/// honoring `hierarchical_memory_limit`, ignoring unlimited sentinels
/// (`>= 1 << 60`), and subtracting `total_inactive_file` (or `inactive_file`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_cgroup_v1_available_mb(
    limit_raw: &str,
    usage_raw: &str,
    stat_raw: &str,
) -> Option<u64> {
    let direct_limit = limit_raw
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|&v| v < CGROUP_V1_UNLIMITED_THRESHOLD);
    let usage_bytes = usage_raw.trim().parse::<u64>().ok()?;

    let mut hier_limit: Option<u64> = None;
    let mut total_inactive_file: Option<u64> = None;
    let mut inactive_file: u64 = 0;
    for line in stat_raw.lines() {
        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("hierarchical_memory_limit") => {
                hier_limit = parts
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&v| v < CGROUP_V1_UNLIMITED_THRESHOLD);
            }
            Some("total_inactive_file") => {
                total_inactive_file = parts.next().and_then(|v| v.parse::<u64>().ok());
            }
            Some("inactive_file") => {
                if let Some(val) = parts.next().and_then(|v| v.parse::<u64>().ok()) {
                    inactive_file = val;
                }
            }
            _ => {}
        }
    }

    let effective_limit = match (direct_limit, hier_limit) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => return None,
    };
    let reclaimable = total_inactive_file.unwrap_or(inactive_file);
    let working_set = usage_bytes.saturating_sub(reclaimable);
    Some(effective_limit.saturating_sub(working_set) / (1024 * 1024))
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
        let steady = (active as u64).saturating_sub(warming);
        let reserved = warming
            .saturating_mul(self.config.slot_reserve_mb)
            .saturating_add(steady.saturating_mul(self.config.steady_state_reserve_mb));
        let projected_avail = avail_mb.saturating_sub(reserved);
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
    use std::fs;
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
    fn parses_hierarchical_cgroup_v2_subpath_and_cgroup_v1_with_sentinels() {
        let tmp = tempfile::tempdir().unwrap();
        let cg_root = tmp.path().join("cgroup");
        let parent_slice = cg_root.join("system.slice");
        let leaf_service = parent_slice.join("pm-lake-merge.service");
        fs::create_dir_all(&leaf_service).unwrap();

        // Leaf has `memory.max = max`, while parent slice enforces 16 GiB limit.
        fs::write(leaf_service.join("memory.max"), "max\n").unwrap();
        fs::write(
            leaf_service.join("memory.current"),
            format!("{}\n", 2u64 << 30),
        )
        .unwrap();
        fs::write(
            parent_slice.join("memory.max"),
            format!("{}\n", 16u64 << 30),
        )
        .unwrap();
        fs::write(
            parent_slice.join("memory.current"),
            format!("{}\n", 12u64 << 30),
        )
        .unwrap();
        fs::write(
            parent_slice.join("memory.stat"),
            format!("inactive_file {}\n", 6u64 << 30),
        )
        .unwrap();

        let proc_cg = tmp.path().join("proc_self_cgroup");
        fs::write(&proc_cg, "0::/system.slice/pm-lake-merge.service\n").unwrap();
        // Parent working set = 12 - 6 = 6 GiB -> 10 GiB (10240 MiB) available.
        assert_eq!(
            read_cgroup_available_mb_from_fs(&proc_cg, &cg_root),
            Some(10240)
        );

        // Now add a tighter leaf limit (8 GiB, 3 GiB working set -> 5 GiB = 5120 MiB).
        fs::write(leaf_service.join("memory.max"), format!("{}\n", 8u64 << 30)).unwrap();
        fs::write(
            leaf_service.join("memory.current"),
            format!("{}\n", 4u64 << 30),
        )
        .unwrap();
        fs::write(
            leaf_service.join("memory.stat"),
            format!("inactive_file {}\n", 1u64 << 30),
        )
        .unwrap();
        assert_eq!(
            read_cgroup_available_mb_from_fs(&proc_cg, &cg_root),
            Some(5120)
        );

        // cgroup v1: direct limit is unlimited sentinel (9223372036854771712),
        // hierarchical_memory_limit is 16 GiB, usage 10 GiB, total_inactive_file 4 GiB -> 10 GiB.
        let v1_root = tmp.path().join("cgroup_v1");
        let v1_leaf = v1_root.join("memory/docker/abc123");
        fs::create_dir_all(&v1_leaf).unwrap();
        fs::write(
            v1_leaf.join("memory.limit_in_bytes"),
            "9223372036854771712\n",
        )
        .unwrap();
        fs::write(
            v1_leaf.join("memory.usage_in_bytes"),
            format!("{}\n", 10u64 << 30),
        )
        .unwrap();
        fs::write(
            v1_leaf.join("memory.stat"),
            format!(
                "hierarchical_memory_limit {}\ntotal_inactive_file {}\n",
                16u64 << 30,
                4u64 << 30
            ),
        )
        .unwrap();
        let proc_cg_v1 = tmp.path().join("proc_self_cgroup_v1");
        fs::write(&proc_cg_v1, "4:memory:/docker/abc123\n").unwrap();
        assert_eq!(
            read_cgroup_available_mb_from_fs(&proc_cg_v1, &v1_root),
            Some(10240)
        );

        // Both v1 direct and hierarchical unlimited sentinels -> None.
        assert_eq!(
            parse_cgroup_v1_available_mb(
                "9223372036854771712\n",
                "1073741824\n",
                "hierarchical_memory_limit 9223372036854771712\n"
            ),
            None
        );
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

        // Even after warmup expires (t+35s), if avail dropped to 10 GiB, steady-state
        // reserve (2 GiB) keeps 10 - 2 = 8 GiB < 9 GiB -> still safely throttled!
        avail.store(10 * 1024, Ordering::SeqCst);
        assert!(!gate.can_admit(1, t0 + Duration::from_secs(35)));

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
        // Scenario 1: Task A ran past the 30s warmup window; Task B starts at t+32s
        // (pruning A's expired warmup, leaving A with 2 GiB steady-state reserve);
        // then A finishes at t+33s. A's exit must NOT drop B's active warmup reservation!
        let avail = Arc::new(AtomicU64::new(12 * 1024));
        let cfg = MemoryGateConfig::from_limits(3072, 8192);
        let mut gate = MemoryGate::new(cfg, MockProbe(Arc::clone(&avail)));
        let t0 = Instant::now();

        assert!(gate.can_admit(0, t0));
        let tok_a = gate.record_launch(t0);

        let t1 = t0 + Duration::from_secs(32);
        // A's warmup expired -> steady reserve 2 GiB: 12 - 2 = 10 GiB >= 9 GiB -> B admitted.
        assert!(gate.can_admit(1, t1));
        let tok_b = gate.record_launch(t1);

        // A exits at t+33s, freeing memory up to 13 GiB, while B is still warming (1s old).
        let t2 = t0 + Duration::from_secs(33);
        avail.store(13 * 1024, Ordering::SeqCst);
        gate.record_finish(tok_a);
        // B's 6 GiB warmup reservation MUST remain: 13 GiB - 6 GiB = 7 GiB < 9 GiB -> blocked!
        assert!(
            !gate.can_admit(1, t2),
            "exiting expired task A must not clear warming task B's reservation"
        );

        // Once B's warmup window expires at t+65s, steady reserve is 2 GiB -> 13 - 2 = 11 >= 9 -> admitted.
        let t3 = t0 + Duration::from_secs(65);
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
        // Finishing A clears the last warmup reservation -> next job admitted if active=1 (13 - 2 >= 9).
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
