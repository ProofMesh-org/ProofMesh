//! Process memory watermark sampling (current and peak working set).
//!
//! * Windows: `GetProcessMemoryInfo` (`WorkingSetSize` / `PeakWorkingSetSize`).
//! * Linux: `/proc/self/status` (`VmRSS` / `VmHWM`).
//! * Other platforms: `(0, 0)`; the memory circuit breaker then only fires for
//!   an explicit `--max-memory-mb 0` ("no memory budget").
//!
//! Values are rounded down to whole MiB, so `current_mb >= limit_mb` is a
//! conservative trigger.  Unit tests that need a deterministic breach use
//! `--max-memory-mb 0`: the daemon documents and enforces that a zero
//! watermark always halts before the first subtask.

/// A point-in-time memory sample in MiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemorySample {
    /// Current resident / working-set size.
    pub current_mb: u64,
    /// Peak resident / working-set size since process start.
    pub peak_mb: u64,
}

#[cfg(windows)]
mod platform {
    use super::MemorySample;
    use std::ffi::c_void;

    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
    }

    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    const MIB: u64 = 1024 * 1024;

    pub fn sample() -> MemorySample {
        let mut counters = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            page_fault_count: 0,
            peak_working_set_size: 0,
            working_set_size: 0,
            quota_peak_paged_pool_usage: 0,
            quota_paged_pool_usage: 0,
            quota_peak_non_paged_pool_usage: 0,
            quota_non_paged_pool_usage: 0,
            pagefile_usage: 0,
            peak_pagefile_usage: 0,
        };
        // SAFETY: the handle is the current-process pseudo handle (no close
        // needed) and `counters` is a valid writable PROCESS_MEMORY_COUNTERS
        // whose `cb` field is initialised to its own size.
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        if ok == 0 {
            return MemorySample::default();
        }
        MemorySample {
            current_mb: (counters.working_set_size as u64) / MIB,
            peak_mb: (counters.peak_working_set_size as u64) / MIB,
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::MemorySample;

    fn status_kb(field: &str) -> Option<u64> {
        let text = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(field) {
                let value = rest.trim_start_matches(':').split_whitespace().next()?;
                return value.parse::<u64>().ok();
            }
        }
        None
    }

    pub fn sample() -> MemorySample {
        MemorySample {
            current_mb: status_kb("VmRSS").unwrap_or(0) / 1024,
            peak_mb: status_kb("VmHWM").unwrap_or(0) / 1024,
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::MemorySample;

    pub fn sample() -> MemorySample {
        MemorySample::default()
    }
}

/// Sample the current and peak working set of this process, in MiB.
pub fn memory_sample() -> MemorySample {
    platform::sample()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_never_exceeds_peak_on_measured_platforms() {
        let sample = memory_sample();
        assert!(
            sample.current_mb <= sample.peak_mb || sample.peak_mb == 0,
            "current {} MiB should not exceed peak {} MiB",
            sample.current_mb,
            sample.peak_mb
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_reports_a_nonzero_working_set() {
        let sample = memory_sample();
        assert!(
            sample.current_mb > 0,
            "GetProcessMemoryInfo returned zero RSS"
        );
        assert!(sample.peak_mb >= sample.current_mb);
    }
}
