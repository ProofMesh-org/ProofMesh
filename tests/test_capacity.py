"""Memory pressure checks with synthetic procfs and cgroup files."""

import pytest

from proofmesh import capacity


@pytest.fixture
def memory_files(tmp_path):
    proc = tmp_path / "proc"
    (proc / "self").mkdir(parents=True)
    (proc / "self/cgroup").write_text("0::/worker\n")
    (proc / "meminfo").write_text("MemTotal: 33554432 kB\nMemAvailable: 16777216 kB\n")
    cgroups = tmp_path / "cgroup"
    (cgroups / "worker").mkdir(parents=True)
    return proc, cgroups


def test_worker_recovers_when_cgroup_usage_is_reclaimable(memory_files, monkeypatch):
    proc, cgroups = memory_files
    group = cgroups / "worker"
    (group / "memory.max").write_text(str(8 * capacity.GIB))
    (group / "memory.current").write_text(str(7 * capacity.GIB))
    stat = group / "memory.stat"
    stat.write_text(f"inactive_file 0\nactive_file {4 * capacity.GIB}\n")
    sample = capacity.sample_memory
    monkeypatch.setattr(capacity, "sample_memory", lambda: sample(proc, cgroups))
    pressure = capacity.MemoryPressure()

    before = pressure.status(now=0)
    assert before["available_bytes"] == capacity.GIB
    assert before["paused"]

    stat.write_text(f"inactive_file {4 * capacity.GIB}\nactive_file 0\n")
    assert pressure.status(now=1)["paused"]
    assert pressure.status(now=2)["paused"]
    after = pressure.status(now=3)
    assert after["available_bytes"] == 5 * capacity.GIB
    assert not after["paused"]


def test_worker_respects_ancestor_and_host_headroom(memory_files):
    proc, cgroups = memory_files
    (proc / "meminfo").write_text("MemTotal: 33554432 kB\nMemAvailable: 3145728 kB\n")
    group = cgroups / "worker"
    (group / "memory.max").write_text(str(8 * capacity.GIB))
    (group / "memory.current").write_text(str(7 * capacity.GIB))
    (group / "memory.stat").write_text(f"inactive_file {5 * capacity.GIB}\n")
    (cgroups / "memory.max").write_text(str(12 * capacity.GIB))
    (cgroups / "memory.current").write_text(str(11 * capacity.GIB))
    (cgroups / "memory.stat").write_text(f"inactive_file {3 * capacity.GIB}\n")

    sample = capacity.sample_memory(proc, cgroups)
    assert sample.total_bytes == 8 * capacity.GIB
    assert sample.cgroup_remaining_bytes == 4 * capacity.GIB
    assert sample.available_bytes == 3 * capacity.GIB


@pytest.mark.parametrize("stat", [None, "inactive_file unavailable\n"])
def test_worker_falls_back_to_raw_usage_without_inactive_file(memory_files, stat):
    proc, cgroups = memory_files
    group = cgroups / "worker"
    (group / "memory.max").write_text(str(8 * capacity.GIB))
    (group / "memory.current").write_text(str(7 * capacity.GIB))
    if stat is not None:
        (group / "memory.stat").write_text(stat)

    assert capacity.sample_memory(proc, cgroups).available_bytes == capacity.GIB


def test_worker_clamps_inactive_file_to_accounted_usage(memory_files):
    proc, cgroups = memory_files
    group = cgroups / "worker"
    (group / "memory.max").write_text(str(8 * capacity.GIB))
    (group / "memory.current").write_text(str(capacity.GIB))
    (group / "memory.stat").write_text(f"inactive_file {3 * capacity.GIB}\n")

    assert capacity.sample_memory(proc, cgroups).available_bytes == 8 * capacity.GIB


def test_worker_reads_v1_memory_controller_on_hybrid_host(memory_files):
    proc, cgroups = memory_files
    (proc / "self/cgroup").write_text("0::/\n5:blkio:/worker\n4:memory:/worker\n")
    group = cgroups / "memory/worker"
    group.mkdir(parents=True)
    (group / "memory.limit_in_bytes").write_text(str(8 * capacity.GIB))
    (group / "memory.usage_in_bytes").write_text(str(7 * capacity.GIB))
    (group / "memory.oom_control").write_text("oom_kill_disable 0\nunder_oom 0\noom_kill 2\n")

    sample = capacity.sample_memory(proc, cgroups)
    assert sample.total_bytes == 8 * capacity.GIB
    assert sample.available_bytes == capacity.GIB
    assert sample.cgroup_oom_kill == 2
