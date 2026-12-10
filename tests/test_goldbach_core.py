"""Core contract tests for Goldbach external sync, outbox state machine, and import_gap."""

from __future__ import annotations

import pytest

from proofmesh import goldbach_policy
from proofmesh.goldbach_host import (
    ErrorClass,
    GoldbachOutboxStore,
    GoldbachSyncStateStore,
    IllegalStateTransition,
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
