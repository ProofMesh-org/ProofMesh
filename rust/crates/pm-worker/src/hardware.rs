//! Best-effort Linux hardware inventory. Scheduling uses separate pressure samples.
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub(crate) struct Cache(Option<(Instant, Value)>);
impl Cache {
    fn get(&mut self, now: Instant, sample: impl FnOnce() -> Option<Value>) -> Option<&Value> {
        if self
            .0
            .as_ref()
            .is_none_or(|(at, _)| now.duration_since(*at) >= Duration::from_secs(60))
        {
            if let Some(value) = sample() {
                self.0 = Some((now, value));
            }
        }
        self.0.as_ref().map(|(_, v)| v)
    }
    pub fn local(&mut self, now: Instant) -> Option<&Value> {
        self.get(now, || {
            sample(
                Path::new("/proc"),
                Path::new("/sys/fs/cgroup"),
                Path::new("/"),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()?
                    .as_secs_f64(),
            )
        })
    }
}
fn text(path: &Path) -> String {
    String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned()
}
fn field<'a>(input: &'a str, key: &str) -> Option<&'a str> {
    input
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim())
}
fn cpu(info: &str) -> Value {
    let model = field(info, "model name")
        .or_else(|| field(info, "hardware"))
        .unwrap_or("Unknown CPU");
    let mhz = field(info, "cpu mhz")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| (0.0..1_000_000.0).contains(v));
    let cores: BTreeSet<_> = info
        .split("\n\n")
        .filter_map(|block| Some((field(block, "physical id")?, field(block, "core id")?)))
        .collect();
    let logical = info
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim() == "processor")
        .count();
    let logical = if logical == 0 {
        std::thread::available_parallelism().map_or(1, usize::from)
    } else {
        logical
    };
    json!({"model":model,"arch":std::env::consts::ARCH,"mhz":mhz,"logical_cores":logical,"physical_cores":(!cores.is_empty()).then_some(cores.len())})
}
fn cgroup(proc: &Path, root: &Path) -> (Value, Value) {
    let groups = text(&proc.join("self/cgroup"));
    let mut container =
        json!({"memory_max_bytes":null,"cpu_quota":null,"cpu_period":null,"pids_max":null});
    let Some(path) = groups.lines().find_map(|l| l.strip_prefix("0::")) else {
        return (container, Value::Null);
    };
    let relative = Path::new(path.trim_start_matches('/'));
    let mut group = root.to_owned();
    if relative
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        for component in relative.components() {
            let next = group.join(component);
            if !next.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                break;
            }
            group = next;
        }
    }
    let counter = |key: &str| text(&group.join(key)).trim().parse::<u64>().ok();
    container["memory_max_bytes"] = json!(counter("memory.max"));
    container["pids_max"] = json!(counter("pids.max"));
    let limits = text(&group.join("cpu.max"));
    if let [q, p] = limits.split_whitespace().collect::<Vec<_>>().as_slice() {
        if let (Ok(quota), Ok(period)) = (q.parse::<u64>(), p.parse::<u64>()) {
            if period > 0 {
                container["cpu_quota"] = quota.into();
                container["cpu_period"] = period.into();
            }
        }
    }
    let stats = text(&group.join("cpu.stat"));
    let stat = |key: &str| {
        stats.lines().find_map(|line| {
            let mut parts = line.split_whitespace();
            if parts.next()? != key {
                return None;
            }
            let n = parts.next()?.parse::<u64>().ok()?;
            parts.next().is_none().then_some(n)
        })
    };
    let throttle = stat("nr_throttled")
        .zip(stat("throttled_usec"))
        .map(|(nr, us)| json!({"nr_throttled":nr,"throttled_usec":us}));
    (container, json!(throttle))
}
fn sample(proc: &Path, root: &Path, disk: &Path, now: f64) -> Option<Value> {
    let memory = text(&proc.join("meminfo"));
    let bytes = |key: &str| {
        field(&memory, key)?
            .strip_suffix("kB")?
            .trim()
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    let (container, throttle) = cgroup(proc, root);
    let (total, free) = rustix::fs::statvfs(disk)
        .map(|s| {
            (
                s.f_blocks.saturating_mul(s.f_frsize),
                s.f_bavail.saturating_mul(s.f_frsize),
            )
        })
        .unwrap_or_default();
    let kernel = text(&proc.join("sys/kernel/osrelease"));
    let raw = json!({"collected_at":now,"cpu":cpu(&text(&proc.join("cpuinfo"))),
        "memory":{"total_bytes":bytes("MemTotal").unwrap_or_default(),"available_bytes":bytes("MemAvailable")},
        "container":container,"cpu_throttle":throttle,"disk":{"total_bytes":total,"free_bytes":free},
        "system":{"kernel":if kernel.trim().is_empty(){"unknown"}else{kernel.trim()},"os":"Linux"}});
    pm_domain::sanitize_hardware(&raw, now).map(|s| s.value)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an isolated Linux cgroup v2 with a 512 MiB memory limit"]
    fn reports_container_limit_separately_from_host_memory() {
        let sample = Cache::default().local(Instant::now()).unwrap().clone();
        let host_kib: u64 = field(&text(Path::new("/proc/meminfo")), "MemTotal")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(sample["memory"]["total_bytes"], host_kib * 1024);
        assert_eq!(sample["container"]["memory_max_bytes"], 512 * 1024 * 1024);
        assert_ne!(
            sample["memory"]["total_bytes"],
            sample["container"]["memory_max_bytes"]
        );
    }

    #[test]
    fn physical_cores_are_socket_core_pairs() {
        let mut info = String::new();
        for i in 0..4 {
            info+=&format!("processor : {i}\nmodel name : CPU {i}\ncpu MHz : {}\nphysical id : {}\ncore id : {}\n\n",2400+i,i/2,i%2);
        }
        let parsed = cpu(&info);
        assert_eq!(parsed["model"], "CPU 0");
        assert_eq!(parsed["mhz"], 2400.0);
        assert_eq!(parsed["physical_cores"], 4);
        info += "processor: 4\nphysical id: 0\ncore id: 1\n";
        assert_eq!(cpu(&info)["physical_cores"], 4);
        assert_eq!(cpu(&info)["logical_cores"], 5);
    }
    #[test]
    fn refresh_at_sixty_seconds_and_keep_last_good_sample() {
        let mut cache = Cache::default();
        let start = Instant::now();
        let mut calls = 0;
        for (ms, want) in [(0, 1), (10000, 1), (59999, 1), (60000, 2)] {
            let result = cache
                .get(start + Duration::from_millis(ms), || {
                    calls += 1;
                    Some(json!({"collected_at":calls}))
                })
                .unwrap();
            assert_eq!(result["collected_at"], want);
        }
        assert_eq!(calls, 2);
        assert_eq!(
            cache
                .get(start + Duration::from_secs(120), || None)
                .unwrap()["collected_at"],
            2
        );
    }
    #[test]
    fn mounted_cgroup_v2_and_portable_disk_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let proc = dir.join("proc");
        let mount = dir.join("cgroup");
        fs::create_dir_all(proc.join("self")).unwrap();
        fs::create_dir(&mount).unwrap();
        fs::write(mount.join("memory.max"), "4096").unwrap();
        fs::write(mount.join("cpu.max"), "25000 100000").unwrap();
        fs::write(
            mount.join("cpu.stat"),
            b"invalid\xff field count\n\nnr_throttled 3\nthrottled_usec 77\n",
        )
        .unwrap();
        fs::write(dir.join("memory.max"), "9999").unwrap();
        fs::write(proc.join("meminfo"), "MemTotal: 10 kB\nMemAvailable: 5 kB").unwrap();
        let disk = rustix::fs::statvfs(dir).unwrap();
        for path in ["/container/child", "/.."] {
            fs::write(proc.join("self/cgroup"), format!("0::{path}\n")).unwrap();
            let s = sample(&proc, &mount, dir, 123.).unwrap();
            assert_eq!(s["container"]["memory_max_bytes"], 4096);
            assert_eq!(s["container"]["cpu_quota"], 25000);
            assert_eq!(s["memory"]["available_bytes"], 5120);
            assert_eq!(
                s["cpu_throttle"],
                json!({"nr_throttled":3,"throttled_usec":77})
            );
            assert_eq!(s["disk"]["total_bytes"], disk.f_blocks * disk.f_frsize);
            assert!(s["disk"]["free_bytes"].as_u64().unwrap() > 0);
        }
        fs::write(proc.join("self/cgroup"), "1:memory:/").unwrap();
        let s = sample(&proc, &mount, dir, 123.).unwrap();
        assert!(s["container"]["memory_max_bytes"].is_null());
        assert!(s["cpu_throttle"].is_null());
    }
}
