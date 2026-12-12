"""CompileLock single-slot workers keep verifier slot capacity in sync (#413 §6)."""

from __future__ import annotations

import threading

import pytest

from proofmesh.capacity import WorkspaceLock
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


def test_workspace_lock_serializes_builders_and_allows_readers():
    lock = WorkspaceLock()
    entered = threading.Event()
    release = threading.Event()
    reader_entered = threading.Event()

    def build():
        with lock.write():
            entered.set()
            release.wait(2)

    def reader():
        with lock.read():
            reader_entered.set()

    writer = threading.Thread(target=build)
    writer.start()
    assert entered.wait(1)
    read_thread = threading.Thread(target=reader)
    read_thread.start()
    assert not reader_entered.wait(.05)
    release.set()
    writer.join(1)
    read_thread.join(1)
    assert reader_entered.is_set()


def test_workspace_lock_allows_parallel_readers():
    lock = WorkspaceLock()
    entered = threading.Barrier(2)
    finished = []

    def reader():
        with lock.read():
            entered.wait(1)
            finished.append(True)

    threads = [threading.Thread(target=reader) for _ in range(2)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(1)
    assert len(finished) == 2


def test_nested_workspace_locks_and_upgrade_failure():
    lock = WorkspaceLock()
    with lock.write(), lock.write(), lock.read(), lock.read():
        pass
    with lock.read(), pytest.raises(RuntimeError, match="upgrade"):
        with lock.write():
            pass
    with pytest.raises(ValueError):
        with lock.write():
            raise ValueError
    with lock.read():
        pass


def test_withdrawn_writer_wakes_waiting_reader(monkeypatch):
    from concurrent.futures import ThreadPoolExecutor

    lock = WorkspaceLock()
    condition = lock._condition
    writer_waiting = threading.Event()
    reader_waiting = threading.Event()
    wait = condition.wait

    def interrupt_writer(timeout=None):
        if not writer_waiting.is_set():
            writer_waiting.set()
            assert wait(5) and reader_waiting.is_set()
            raise InterruptedError
        reader_waiting.set()
        condition.notify_all()
        assert wait(5), "reader was not notified when the pending writer withdrew"
        return True

    def writer():
        with pytest.raises(InterruptedError), lock.write():
            pytest.fail("writer should be interrupted before entering")

    def reader():
        with lock.read():
            return True

    with ThreadPoolExecutor(max_workers=2) as executor, lock.read():
        monkeypatch.setattr(condition, "wait", interrupt_writer)
        writer_done = executor.submit(writer)
        assert writer_waiting.wait(5)
        reader_done = executor.submit(reader)
        writer_done.result(timeout=5)
        assert reader_done.result(timeout=5)
