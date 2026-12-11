"""Core contract tests for Goldbach external sync, outbox state machine, and import_gap."""

from __future__ import annotations

import json
from concurrent.futures import ThreadPoolExecutor
import subprocess
import sys
from threading import Event

import pytest

from proofmesh import goldbach_policy
from proofmesh.checkpoint_log import CHECKPOINT_ENABLED_ENV, CHECKPOINT_PATH_ENV
from proofmesh.goldbach_host import (
    ErrorClass,
    GoldbachOutboxStore,
    GoldbachSyncStateStore,
    IllegalStateTransition,
    OutboxReconciler,
    OutboxState,
    classify_external_error,
    deterministic_submission_uuid,
    make_idempotency_key,
    validate_gateway_transition,
    validate_outbox_transition,
)
from proofmesh.goldbach_runtime import GoldbachSyncRuntime
from proofmesh.import_gap import normalize_goldbach_statement, public_gap
from proofmesh.verifier import Verifier


def test_goldbach_pure_contracts_and_state_machines():
    assert normalize_goldbach_statement("n%2 = 0") == "n % 2 = 0"
    gap = public_gap({
        "id": "L-demo-1",
        "module": "Conjectures.Demo.GapOne",
        "statement": "∀ n : Nat, n%2 = n%2",
        "imports": ["Mathlib"],
    })
    assert gap["task_id"] == "L-demo-1"
    assert gap["module_name"] == "Conjectures.Demo.GapOne"
    assert "n % 2" in gap["frozen_statement"]

    assert validate_outbox_transition(OutboxState.PENDING, OutboxState.DISPATCHING) is OutboxState.DISPATCHING
    with pytest.raises(IllegalStateTransition):
        validate_outbox_transition(OutboxState.RECONCILED, OutboxState.PENDING)
    assert validate_gateway_transition("claiming", "claimed") == "claimed"

    key = make_idempotency_key("submit", "L-demo-1", artifact_sha256="a" * 64)
    assert deterministic_submission_uuid(key) == deterministic_submission_uuid(key)
    err_class, _ = classify_external_error("HTTP 503 service unavailable", status_code=503)
    assert err_class is ErrorClass.RETRYABLE


def test_goldbach_pg_outbox_policy_sync_state_and_runtime(pg_db):
    goldbach_policy.publish_pool(pg_db, 2, ["L-demo-1", "L-demo-2"])
    snap = goldbach_policy.snapshot(pg_db, default_limit=2)
    assert snap["value"]["focus_limit"] == 2
    assert snap["candidates"] == ["L-demo-1", "L-demo-2"]

    outbox = GoldbachOutboxStore(pg_db)
    entry, created = outbox.enqueue_intent("submit", "L-demo-1", artifact_sha256="b" * 64, now=1000.0)
    assert created and entry["state"] == OutboxState.PENDING.value
    key = entry["idempotency_key"]
    _, dispatched = outbox.begin_dispatch(key, now=1001.0)
    assert dispatched
    outbox.record_remote_accepted(key, remote_ref="sub-1", now=1002.0)
    reconciled = outbox.mark_reconciled(key, now=1003.0)
    assert reconciled["state"] == OutboxState.RECONCILED.value

    sync_state = GoldbachSyncStateStore(pg_db)
    assert sync_state.should_run_tier("priority", 15.0, now=1000.0)
    sync_state.record_sync_run("priority", checked=1, now=1000.0)
    assert not sync_state.should_run_tier("priority", 15.0, now=1005.0)

    runtime = GoldbachSyncRuntime(pg_db, Verifier("mock"))
    task_id = runtime.create_task(
        task_id="L-demo-1",
        module_name="Conjectures.Demo.GapOne",
        frozen_statement="True",
        imports=[],
    )
    assert task_id == "L-demo-1"


@pytest.mark.parametrize("backend", ["memory", "pg"])
def test_reconciler_defers_while_same_intent_is_dispatching(backend, request):
    if backend == "pg":
        db = request.getfixturevalue("pg_db")
    else:
        from proofmesh.goldbach_gateway import _MemoryRuntimeSettingsDB

        db = _MemoryRuntimeSettingsDB()
    first = OutboxReconciler(GoldbachOutboxStore(db))
    second = OutboxReconciler(GoldbachOutboxStore(db))
    intent = {"action": "submit", "task_id": "L-demo-1", "artifact_sha256": "b" * 64}
    started = Event()
    release = Event()
    calls = []

    def dispatch(entry):
        calls.append(entry["submission_uuid"])
        if not started.is_set():
            started.set()
            assert release.wait(timeout=10)
        return "remote-1"

    with ThreadPoolExecutor(max_workers=2) as executor:
        owner = executor.submit(first.execute, **intent, dispatch=dispatch)
        try:
            assert started.wait(timeout=10)
            contender = executor.submit(second.execute, **intent, dispatch=dispatch)
            entry, outcome = contender.result(timeout=5)
            assert (outcome, entry["state"], entry["attempts"]) == ("deferred", "DISPATCHING", 1)
            other, outcome = second.execute(**(intent | {"task_id": "L-demo-2"}), dispatch=lambda _: "remote-2")
            assert (outcome, other["remote_ref"]) == ("reconciled", "remote-2")
            assert len(calls) == 1
        finally:
            release.set()
        entry, outcome = owner.result(timeout=5)
    assert (outcome, entry["state"], entry["attempts"]) == ("reconciled", "RECONCILED", 1)
    assert calls == [entry["submission_uuid"]]


def test_reconciler_recovers_after_dispatch_process_exits(pg_db):
    child = """
import os
import sys
from proofmesh.db import ProofMeshDB
from proofmesh.goldbach_host import GoldbachOutboxStore, OutboxReconciler

db = ProofMeshDB(schema=sys.argv[1], must_exist=True)
OutboxReconciler(GoldbachOutboxStore(db)).execute(
    action="submit", task_id="L-demo-1", artifact_sha256="b" * 64,
    dispatch=lambda entry: os._exit(31),
)
"""
    result = subprocess.run([sys.executable, "-c", child, pg_db.schema], timeout=15)
    assert result.returncode == 31

    store = GoldbachOutboxStore(pg_db)
    [abandoned] = store.list_entries()
    assert (abandoned["state"], abandoned["attempts"]) == ("DISPATCHING", 1)
    calls = []

    def dispatch(entry):
        calls.append(entry["submission_uuid"])
        return "remote-1"

    entry, outcome = OutboxReconciler(store).execute(
        action="submit", task_id="L-demo-1", artifact_sha256="b" * 64, dispatch=dispatch,
    )
    assert (outcome, entry["state"], entry["attempts"]) == ("reconciled", "RECONCILED", 2)
    assert calls == [abandoned["submission_uuid"]]


@pytest.mark.parametrize("backend", ["memory", "pg"])
def test_reconciler_returns_results_when_checkpoint_logging_is_enabled(backend, request, monkeypatch, tmp_path):
    if backend == "pg":
        db = request.getfixturevalue("pg_db")
    else:
        from proofmesh.goldbach_gateway import _MemoryRuntimeSettingsDB

        db = _MemoryRuntimeSettingsDB()
    log_path = tmp_path / "checkpoints.jsonl"
    monkeypatch.setenv(CHECKPOINT_ENABLED_ENV, "1")
    monkeypatch.setenv(CHECKPOINT_PATH_ENV, str(log_path))

    store = GoldbachOutboxStore(db)
    reconciler = OutboxReconciler(store, base_backoff=4.0, jitter_ratio=0.0)
    intent = {"action": "submit", "task_id": "L-demo-1", "artifact_sha256": "b" * 64}

    def unavailable(_):
        raise TimeoutError("connection timed out")

    pending, outcome = reconciler.execute(**intent, dispatch=unavailable, now=1000.0)
    assert (outcome, pending["state"], pending["next_retry_at"]) == ("deferred", "FAILED_RETRYABLE", 1004.0)

    def disallowed_dispatch(_):
        pytest.fail("outbox dispatched during backoff")

    deferred, outcome = reconciler.execute(**intent, dispatch=disallowed_dispatch, now=1001.0)
    assert outcome == "deferred"
    assert deferred == pending

    committed = []
    complete, outcome = reconciler.execute(
        **intent, dispatch=lambda _: "remote-1", local_commit=committed.append, now=1004.0,
    )
    assert (outcome, complete["state"], complete["remote_ref"]) == ("reconciled", "RECONCILED", "remote-1")
    assert len(committed) == 1 and committed[0]["submission_uuid"] == pending["submission_uuid"]

    def rejected(_):
        raise ValueError("invalid paper reference")

    other_intent = {**intent, "task_id": "L-demo-2"}
    terminal, outcome = reconciler.execute(**other_intent, dispatch=rejected, now=1004.0)
    assert (outcome, terminal["state"]) == ("terminal", "FAILED_TERMINAL")
    assert store.get(complete["idempotency_key"]) == complete
    assert store.get(terminal["idempotency_key"]) == terminal

    records = [json.loads(line) for line in log_path.read_text(encoding="utf-8").splitlines()]
    dispatch_records = [record for record in records if record["stage"] == "gb.outbox.dispatch"]
    assert [
        (event["task_id"], event["before_state"], event["after_state"], event["outcome"],
         event["detail"]["result_status"], event["detail"]["attempts"])
        for event in dispatch_records
    ] == [
        ("L-demo-1", "PENDING", "FAILED_RETRYABLE", "conflict", "deferred", 1),
        ("L-demo-1", "FAILED_RETRYABLE", "FAILED_RETRYABLE", "conflict", "deferred", 1),
        ("L-demo-1", "FAILED_RETRYABLE", "RECONCILED", "ok", "reconciled", 2),
        ("L-demo-2", "PENDING", "FAILED_TERMINAL", "error", "terminal", 1),
    ]
    assert [event["outbox_key"] for event in dispatch_records] == [
        pending["idempotency_key"], pending["idempotency_key"],
        complete["idempotency_key"], terminal["idempotency_key"],
    ]
    assert all(event["detail"]["action"] == "submit" and event["elapsed_ms"] >= 0 for event in dispatch_records)
