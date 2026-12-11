"""CompileLock single-slot workers keep verifier slot capacity in sync (#413 §6)."""

from __future__ import annotations

import pytest

from proofmesh.verifier import cgroup_v2_cores
from proofmesh.worker import VerifierWorker


def _make_worker(**kwargs):
    return VerifierWorker(
        "http://host.invalid",
        token="tok",
        backend="lean",
        sandbox_external=True,
        **kwargs,
    )


def test_compile_lock_worker_shrinks_verifier_slots(tmp_path):
    worker = _make_worker(
        max_concurrency=4,
        compile_lock_path=str(tmp_path / "compile.lock"),
    )
    assert worker.verifier.compile_lock.enabled is True
    assert worker.max_concurrency == 1
    assert worker.verifier.max_concurrency == 1
    assert worker.verifier.slot_threads() == max(1, cgroup_v2_cores())


def test_worker_without_compile_lock_keeps_configured_slots():
    worker = _make_worker(max_concurrency=4)
    if worker.verifier.compile_lock.enabled:
        pytest.skip("compile lock auto-enabled on this host")
    assert worker.max_concurrency == 4
    assert worker.verifier.max_concurrency == 4
    assert worker.verifier.slot_threads() == max(1, cgroup_v2_cores() // 4)