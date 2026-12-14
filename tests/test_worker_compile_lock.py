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


@pytest.mark.parametrize("running_job", [True, False], ids=["active-job", "long-poll"])
def test_due_selfcheck_drains_slots_before_one_probe(monkeypatch, running_job):
    from concurrent.futures import ThreadPoolExecutor

    worker = _make_worker(max_concurrency=3, selfcheck_interval=60)
    monkeypatch.setattr(worker.verifier.compile_lock, "enabled", False)
    worker._selfcheck_reported = "previous"
    worker._selfcheck_due = float("inf")
    monkeypatch.setattr(worker._memory_pressure, "status", lambda: {"paused": False})
    entered = threading.Event()
    finish = threading.Event()
    checking = threading.Event()
    release = threading.Event()
    calls = []

    def claim(wait):
        calls.append(("claim", wait))
        if wait == 5:
            with worker._lock:
                worker._active = int(running_job)
            entered.set()
            assert finish.wait(5)
            with worker._lock:
                worker._active = 0
        return True

    def selfcheck():
        calls.append(("probe", worker._in_flight))
        checking.set()
        assert release.wait(5)
        worker._selfcheck_due = float("inf")
        worker._selfcheck_reported = "new"

    monkeypatch.setattr(worker, "_claim_and_execute", claim)
    monkeypatch.setattr(worker, "_run_selfcheck", selfcheck)
    with ThreadPoolExecutor(max_workers=2) as pool:
        try:
            first = pool.submit(worker.run_once, 5)
            assert entered.wait(5)
            with worker._lock:
                worker._selfcheck_due = 0
            # A spare slot used to claim more work or race a pending long poll.
            assert not worker.run_once()
            assert calls == [("claim", 5)]
            finish.set()
            assert first.result(timeout=5)
            probe = pool.submit(worker.run_once, 2)
            assert checking.wait(5)
            assert not worker.run_once()
            assert calls == [("claim", 5), ("probe", 1)]
            release.set()
            assert probe.result(timeout=5)
        finally:
            finish.set()
            release.set()
    assert calls == [("claim", 5), ("probe", 1), ("claim", 2)]
    assert not worker._selfchecking and worker._in_flight == 0


def test_interrupted_selfcheck_releases_slot_and_respects_pause(monkeypatch):
    worker = _make_worker(max_concurrency=2, selfcheck_interval=60)
    monkeypatch.setattr(worker.verifier.compile_lock, "enabled", False)
    worker._selfcheck_reported = "previous"
    worker._selfcheck_due = 0
    monkeypatch.setattr(worker._memory_pressure, "status", lambda: {"paused": False})
    monkeypatch.setattr(worker, "_claim_and_execute", lambda wait: pytest.fail("unexpected claim"))

    def interrupted():
        raise OSError("probe unavailable")

    monkeypatch.setattr(worker, "_run_selfcheck", interrupted)
    with pytest.raises(OSError, match="probe unavailable"):
        worker.run_once()
    assert not worker._selfchecking and worker._in_flight == 0

    def pause_in_heartbeat():
        worker._dispatch_paused = True

    monkeypatch.setattr(worker, "_run_selfcheck", pause_in_heartbeat)
    assert not worker.run_once()
    assert not worker._selfchecking and worker._in_flight == 0
