"""Worker hardware sampling/cache contracts."""

import json
import threading

from proofmesh.worker import VerifierWorker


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
