"""Best-effort, dependency-free hardware inventory for Worker heartbeats."""

import os
import platform
import re
import shutil
import time
from pathlib import Path


def _meminfo(path=Path("/proc/meminfo")):
    try:
        values = {}
        for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
            key, _, rest = line.partition(":")
            match = re.match(r"\s*(\d+)\s+kB", rest)
            if match:
                values[key] = int(match.group(1)) * 1024
        return values
    except OSError:
        return {}


def _cpuinfo(path=Path("/proc/cpuinfo")):
    try:
        return path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def _cpu_fields(proc=Path("/proc")):
    info = _cpuinfo(proc / "cpuinfo")
    fields = {}
    for line in info.splitlines():
        key, sep, value = line.partition(":")
        if sep:
            fields.setdefault(key.strip().lower(), value.strip())
    model = fields.get("model name") or fields.get("hardware") or platform.processor() or "Unknown CPU"
    mhz = None
    try:
        candidate = float(fields.get("cpu mhz", ""))
        if candidate >= 0 and candidate < 1_000_000:
            mhz = candidate
    except ValueError:
        pass
    physical = None
    try:
        pairs = set()
        for block in info.split("\n\n"):
            record = dict((k.strip().lower(), v.strip()) for line in block.splitlines()
                          for k, sep, v in [line.partition(":")] if sep)
            if "physical id" in record and "core id" in record:
                pairs.add((record["physical id"], record["core id"]))
        physical = len(pairs) or None
    except (ValueError, OSError):
        pass
    return model, physical, mhz


def _cgroup_v2(proc=Path("/proc"), root=Path("/sys/fs/cgroup")):
    """Return cgroup v2 limits/counters only; v1 is intentionally unknown."""
    try:
        lines = (proc / "self/cgroup").read_text(encoding="utf-8", errors="replace").splitlines()
        rel = next(line.partition(":")[2].partition(":")[2] for line in lines
                   if line.startswith("0::"))
        relative = Path(rel.lstrip("/"))
        group = root if ".." in relative.parts else root / relative
        while group != root and not group.is_dir():
            group = group.parent
        if not group.is_dir():
            return None, None, None, None, None, None
        def counter(name):
            try:
                value = (group / name).read_text(encoding="utf-8", errors="replace").strip()
                return int(value) if value.isdecimal() else None
            except (OSError, ValueError):
                return None
        memory = counter("memory.max")
        quota = period = None
        try:
            q, p = (group / "cpu.max").read_text(encoding="utf-8", errors="replace").split()
            if q != "max":
                quota, period = int(q), int(p)
                if quota < 0 or period <= 0:
                    quota = period = None
        except (OSError, ValueError):
            pass
        throttled = None
        try:
            stats = (group / "cpu.stat").read_text(encoding="utf-8", errors="replace")
            data = dict(parts for line in stats.splitlines() if len(parts := line.split()) == 2)
            nr = int(data["nr_throttled"])
            usec = int(data["throttled_usec"])
            throttled = (nr, usec) if nr >= 0 and usec >= 0 else None
        except (OSError, ValueError, KeyError):
            pass
        return memory, quota, period, counter("pids.max"), throttled, True
    except (OSError, StopIteration, ValueError):
        return None, None, None, None, None, None


def sample_hardware(*, now=None, proc=Path("/proc"), cgroups=Path("/sys/fs/cgroup"), disk_path=Path("/")):
    """Collect the #391 whitelist shape using only the Python standard library.

    Host memory comes from /proc/meminfo. Container limits and throttling are
    reported separately from cgroup v2; cgroup v1/unsupported systems stay null.
    """
    now = time.time() if now is None else now
    info = _meminfo(proc / "meminfo")
    model, physical, mhz = _cpu_fields(proc)
    total = info.get("MemTotal")
    available = info.get("MemAvailable")
    if total is None:
        try:
            total = int(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"))
        except (AttributeError, OSError, ValueError):
            total = 0
    if available is None:
        try:
            available = int(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_AVPHYS_PAGES"))
        except (AttributeError, OSError, ValueError):
            available = None
    try:
        disk_total, _, disk_free = shutil.disk_usage(disk_path)
    except (OSError, AttributeError):
        disk_total = disk_free = 0
    # Reuse injected roots when testing and avoid confusing cgroup v1 with v2.
    memory_max, quota, period, pids, throttled, _ = _cgroup_v2(proc, cgroups)
    return {
        "collected_at": float(now),
        "cpu": {"model": model, "arch": platform.machine() or "unknown",
                "logical_cores": max(1, os.cpu_count() or 1), "physical_cores": physical, "mhz": mhz},
        "memory": {"total_bytes": total, "available_bytes": available},
        "container": {"memory_max_bytes": memory_max, "cpu_quota": quota,
                      "cpu_period": period, "pids_max": pids},
        "cpu_throttle": ({"nr_throttled": throttled[0], "throttled_usec": throttled[1]}
                         if throttled is not None else None),
        "disk": {"total_bytes": disk_total, "free_bytes": disk_free},
        "system": {"kernel": platform.release() or "unknown", "os": platform.system() or "unknown"},
    }
