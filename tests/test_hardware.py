"""Worker hardware sampling/cache contracts."""

import json
import threading

from proofmesh.hardware import _cpu_fields
from proofmesh.worker import VerifierWorker


def test_cpu_fields_counts_physical_cores_across_all_cpuinfo_blocks(tmp_path):
    (tmp_path / "cpuinfo").write_text(
        "processor : 0\nmodel name : First CPU\ncpu MHz : 2400\nphysical id : 0\ncore id : 0\n\n"
        "processor : 1\nmodel name : Second CPU\ncpu MHz : 2401\nphysical id : 0\ncore id : 1\n\n"
        "processor : 2\nmodel name : Third CPU\ncpu MHz : 2402\nphysical id : 1\ncore id : 0\n\n"
        "processor : 3\nmodel name : Fourth CPU\ncpu MHz : 2403\nphysical id : 1\ncore id : 1\n",
        encoding="utf-8",
    )
    model, physical, mhz = _cpu_fields(tmp_path)
    assert model == "First CPU"
    assert physical == 4
    assert mhz == 2400.0


def test_hardware_cache_is_first_sample_then_at_sixty_seconds(monkeypatch):
    ticks = iter((0.0, 10.0, 59.999, 60.0))
    samples = []

    def sample():
        value = {"collected_at": len(samples) + 1}
        samples.append(value)
        return value

    worker = object.__new__(VerifierWorker)
    worker._hardware_lock = threading.Lock()
    worker._hardware_sample = None
    worker._hardware_sampled_at = float("-inf")
    monkeypatch.setattr("proofmesh.worker.time.monotonic", lambda: next(ticks))
    monkeypatch.setattr("proofmesh.worker.sample_hardware", sample)

    first = worker._hardware_for_heartbeat()
    assert worker._hardware_for_heartbeat() is first
    assert worker._hardware_for_heartbeat() is first
    fourth = worker._hardware_for_heartbeat()
    assert fourth is not first
    assert len(samples) == 2
    assert json.dumps(fourth)
