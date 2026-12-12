#![cfg(target_os = "linux")]
use pm_executor::capacity::{sample_memory, MemoryPressure, MemorySample};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};
const GIB: u64 = 1 << 30;
fn write(base: &Path, name: &str, value: impl ToString) {
    let path = base.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value.to_string()).unwrap();
}
fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    write(p, "proc/self/cgroup", "0::/worker\n");
    write(
        p,
        "proc/meminfo",
        "MemTotal: 33554432 kB\nMemAvailable: 16777216 kB\n",
    );
    write(p, "groups/worker/memory.max", 8 * GIB);
    write(p, "groups/worker/memory.current", 7 * GIB);
    root
}
fn sample(p: &Path) -> MemorySample {
    sample_memory(&p.join("proc"), &p.join("groups"))
}
#[test]
fn reclaimable_cache_needs_three_spaced_samples() {
    let root = fixture();
    let p = root.path();
    let mut state = MemoryPressure::default();
    let start = Instant::now();
    write(
        p,
        "groups/worker/memory.stat",
        format!("inactive_file 0\nactive_file {}", 4 * GIB),
    );
    assert_eq!(state.update(start, || sample(p)).available_bytes, Some(GIB));
    assert!(state.paused());
    write(
        p,
        "groups/worker/memory.stat",
        format!("inactive_file {}", 4 * GIB),
    );
    for n in 1..=3 {
        let t = start + Duration::from_secs(n);
        assert_eq!(state.update(t, || sample(p)).available_bytes, Some(5 * GIB));
        state.update(t, || panic!("duplicate poll"));
        assert_eq!(state.paused(), n < 3);
    }
}
#[test]
fn host_and_ancestor_headroom() {
    let root = fixture();
    let p = root.path();
    write(
        p,
        "proc/meminfo",
        "MemTotal: 33554432 kB\nMemAvailable: 3145728 kB",
    );
    write(
        p,
        "groups/worker/memory.stat",
        format!("inactive_file {}", 5 * GIB),
    );
    write(p, "groups/memory.max", 12 * GIB);
    write(p, "groups/memory.current", 11 * GIB);
    write(
        p,
        "groups/memory.stat",
        format!("inactive_file {}", 3 * GIB),
    );
    let s = sample(p);
    assert_eq!(s.total_bytes, Some(8 * GIB));
    assert_eq!(s.cgroup_remaining_bytes, Some(4 * GIB));
    assert_eq!(s.available_bytes, Some(3 * GIB));
}
#[test]
fn missing_or_invalid_stats_use_raw_usage() {
    let root = fixture();
    let p = root.path();
    assert_eq!(sample(p).available_bytes, Some(GIB));
    write(p, "groups/worker/memory.stat", "inactive_file unavailable");
    assert_eq!(sample(p).available_bytes, Some(GIB));
}
#[test]
fn clamps_reclaimed_cache() {
    let root = fixture();
    let p = root.path();
    write(p, "groups/worker/memory.current", GIB);
    write(
        p,
        "groups/worker/memory.stat",
        format!("inactive_file {}", 3 * GIB),
    );
    assert_eq!(sample(p).available_bytes, Some(8 * GIB));
}
#[test]
fn hybrid_prefers_explicit_v1_memory() {
    let root = fixture();
    let p = root.path();
    write(
        p,
        "proc/self/cgroup",
        "0::/\n5:blkio:/worker\n4:memory:/worker\n",
    );
    write(p, "groups/memory/worker/memory.limit_in_bytes", 8 * GIB);
    write(p, "groups/memory/worker/memory.usage_in_bytes", 7 * GIB);
    write(p, "groups/memory/worker/memory.oom_control", "oom_kill 2");
    let s = sample(p);
    assert_eq!(s.total_bytes, Some(8 * GIB));
    assert_eq!(s.available_bytes, Some(GIB));
    assert_eq!(s.cgroup_oom_kill, Some(2));
}

#[test]
fn missing_or_low_reading_breaks_recovery_streak() {
    let mut pressure = MemoryPressure::default();
    let start = Instant::now();
    for (second, available) in [
        Some(3 * GIB),
        Some(3 * GIB - 1),
        Some(4 * GIB),
        None,
        Some(4 * GIB),
        Some(3 * GIB),
        Some(7 * GIB / 2),
        Some(7 * GIB / 2),
        Some(7 * GIB / 2),
    ]
    .into_iter()
    .enumerate()
    {
        pressure.update(start + Duration::from_secs(second as u64), || {
            MemorySample {
                available_bytes: available,
                ..Default::default()
            }
        });
        assert_eq!(pressure.paused(), (1..8).contains(&second));
    }
}
