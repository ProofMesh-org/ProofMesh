"""Core contract tests for Goldbach external sync, outbox state machine, and import_gap."""

from __future__ import annotations

import json
from concurrent.futures import ThreadPoolExecutor
import hashlib
import subprocess
import sys
from threading import Event, Lock
from types import SimpleNamespace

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
    gateway_snapshot,
    make_idempotency_key,
    validate_gateway_transition,
    validate_outbox_transition,
)
from proofmesh import goldbach_sync
from proofmesh.goldbach_runtime import GoldbachSyncRuntime, VERIFIER_ROLES, member_roles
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


def test_gateway_snapshot_requires_a_current_readable_certificate(pg_db):
    task_id = "L-certificate-fixture"
    source = "toy source"
    artifact = b"KPRF\x01\x00\xff\x80test"
    source_sha = hashlib.sha256(source.encode("utf-8")).hexdigest()
    artifact_sha = hashlib.sha256(artifact).hexdigest()
    settings = SimpleNamespace(
        lock=Lock(),
        refresh=lambda: None,
        goldbach_account="demo",
        goldbach_claim_mode="manual",
        goldbach_submit_format="kproof",
        certificates_enabled=True,
        service=SimpleNamespace(db=pg_db),
    )
    with pg_db.transaction() as conn:
        conn.execute(
            """INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,merged_source,merge_version)
               VALUES (?,'Demo.Certificate','True','[]','lean','MERGED',?,2)""",
            (task_id, source),
        )
        conn.execute(
            """INSERT INTO nodes(task_id,node_id,statement,imports,status)
               VALUES (?,'fixture-root','True','[]','VERIFIED')""",
            (task_id,),
        )
        conn.execute(
            """INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,
                   status,created_at,artifact_sha256,dependency_json)
               VALUES (?,2,?,'fixture','{}','READY',100,?,'[]')""",
            (task_id, source_sha, artifact_sha),
        )

    for case in (
        (2, source_sha, None, artifact_sha, "[]"),
        (2, source_sha, b"wrong format", hashlib.sha256(b"wrong format").hexdigest(), "[]"),
        (2, source_sha, artifact, "0" * 64, "[]"),
        (2, source_sha, artifact, artifact_sha, "not JSON"),
        (2, "0" * 64, artifact, artifact_sha, "[]"),
        (1, source_sha, artifact, artifact_sha, "[]"),
        (2, source_sha, artifact, artifact_sha, "[]"),
    ):
        with pg_db.transaction() as conn:
            conn.execute(
                """UPDATE certificate_jobs SET merge_version=?,source_sha256=?,artifact=?,
                       artifact_sha256=?,dependency_json=? WHERE task_id=?""",
                (*case, task_id),
            )
        ready = case == (2, source_sha, artifact, artifact_sha, "[]")
        for submit_format in ("kproof", "lean"):
            snapshot = gateway_snapshot(settings, task_id, submit_format=submit_format)
            assert snapshot["certificate_ready"] is ready
            assert snapshot["source"] == (source if ready else None)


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
def test_member_roles_accepts_draft_verifier_tokens():
    # #412 §6: draft_verifier is a legal member role (mirrors the Rust Host's
    # VERIFIER_ROLES); it must not make planner/owner validation explode.
    assert "draft_verifier" in VERIFIER_ROLES
    role, roles = member_roles({"member_id": "m1", "role": "draft_verifier"})
    assert role == "draft_verifier"
    assert roles == frozenset({"draft_verifier"})
    role, _ = member_roles({"member_id": "m1", "roles": ["prover", "draft_verifier"]})
    assert role == "prover"
    with pytest.raises(ValueError):
        member_roles({"member_id": "m1", "roles": ["verifier", "draft_verifier"]})


def test_apply_focus_validates_owner_before_consuming_candidates():
    # #412 §6: an external official claim spent on a candidate whose local owner
    # validation then fails is a lost seat; validation must run first.
    consumed: list = []

    class FakeConn:
        def execute(self, *args, **kwargs):
            raise AssertionError("no SQL expected before owner validation")

    class FakeDB:
        def transaction(self, write=True):
            class _Ctx:
                def __enter__(self):
                    return FakeConn()

                def __exit__(self, *exc):
                    return False

            return _Ctx()

    class FakeService:
        def __init__(self):
            self.db = FakeDB()

        def _validate_planners(self, conn, members):
            raise ValueError("task planner must be a registered member")

    def candidates():
        for key in ("L-demo-1", "L-demo-2"):
            consumed.append(key)
            yield key, {"module_name": "Conjectures.Demo.GapOne"}

    with pytest.raises(ValueError):
        goldbach_sync.apply_focus(FakeService(), candidates(), 1, "m1", [])
    assert consumed == []
