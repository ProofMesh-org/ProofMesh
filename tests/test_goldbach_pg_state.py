"""Regression contracts for the PG-only Goldbach gateway state backend (#286).

The gateway refuses to start without a database connection, the legacy sidecar
backend is reachable only through the explicit ``--allow-file-state`` opt-in, and
PG mode must not write any state file next to ``--state``. Network access is never
exercised here: every case stops before the first Host request.
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace

import pytest

from proofmesh import goldbach_gateway, goldbach_sync
from proofmesh.db import ProofMeshDB
from proofmesh.goldbach_gateway import (
    FileGatewayStateBackend,
    GatewayError,
    PgGatewayStateBackend,
    _resolve_backend,
    main,
)
from proofmesh.goldbach_host import GoldbachSyncStateStore, OutboxState, gateway_priority_snapshot

HOST_URL = "http://127.0.0.1:9"
STATEFUL_ACTIONS = ("run", "sync", "once")
REPO_ROOT = Path(__file__).resolve().parent.parent


def _argv(action, state, repo, *extra):
    return [action, "--state", str(state), "--repo", str(repo), "--url", HOST_URL, *extra]


def _cli(argv, *, env_overrides=None, timeout=30):
    """Run the real CLI entry point in a child process so a regressed gate cannot hang."""
    env = {key: value for key, value in os.environ.items() if key != "PROOFMESH_DATABASE_URL"}
    env["PYTHONPATH"] = os.pathsep.join(filter(None, (str(REPO_ROOT), env.get("PYTHONPATH"))))
    env.update(env_overrides or {})
    return subprocess.run(
        [sys.executable, "-m", "proofmesh.cli", "goldbach-gateway", *argv],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=timeout,
        env=env,
    )


def _namespace(state, *, db=None, allow_file_state=False):
    return argparse.Namespace(state=state, db=db, allow_file_state=allow_file_state)


# The gateway imports ``fcntl`` and is documented as POSIX-only ("the gateway runs
# on a dedicated POSIX machine"), so the CLI gate cannot be observed on Windows:
# the subprocess dies at import before reaching the database check.
posix_only = pytest.mark.skipif(os.name != "posix", reason="goldbach gateway is POSIX-only (fcntl)")


@pytest.mark.parametrize("action", STATEFUL_ACTIONS)
@posix_only
def test_stateful_actions_refuse_to_start_without_database(action, tmp_path):
    repo = tmp_path / "repo"
    repo.mkdir()
    state = tmp_path / "state"

    completed = _cli(_argv(action, state, repo), env_overrides={"PROOFMESH_TOKEN": "test-token"})

    assert completed.returncode != 0
    assert "PROOFMESH_DATABASE_URL" in completed.stderr
    assert "--db" in completed.stderr
    assert "--allow-file-state" in completed.stderr
    # The CLI fails before creating the private state directory or its lock file.
    assert not state.exists()


def test_resolve_backend_requires_database_or_file_opt_in(tmp_path):
    with pytest.raises(GatewayError, match="PROOFMESH_DATABASE_URL"):
        _resolve_backend(_namespace(tmp_path / "state"))


@posix_only
def test_allow_file_state_uses_memory_outbox_and_clears_the_cli_gate(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_DATABASE_URL", raising=False)
    monkeypatch.setenv("PROOFMESH_TOKEN", "test-token")
    monkeypatch.setattr(
        goldbach_gateway,
        "PgGatewayStateBackend",
        lambda *_args, **_kwargs: pytest.fail("--allow-file-state must not open PostgreSQL"),
    )
    repo = tmp_path / "repo"
    repo.mkdir()

    backend = _resolve_backend(_namespace(tmp_path / "backend-state", allow_file_state=True))
    assert isinstance(backend, FileGatewayStateBackend)
    assert backend.is_pg is False
    entry, created = backend.outbox.enqueue_intent("claim", "L-demo-1", now=1.0)
    assert created is True
    assert entry["state"] == OutboxState.PENDING.value
    stored = backend.outbox.get(entry["idempotency_key"])
    assert stored is not None
    assert stored["submission_uuid"] == entry["submission_uuid"]
    # The file backend keeps the ledger in process memory, so a fresh instance starts empty.
    assert FileGatewayStateBackend(tmp_path / "other-state").outbox.get(entry["idempotency_key"]) is None

    # The flag also satisfies the CLI gate: the gateway gets past the DSN check and
    # only stops at the missing catalogue, which is the file backend's behaviour here.
    with pytest.raises(GatewayError, match="sync first"):
        main(_argv("once", tmp_path / "cli-state", repo, "--allow-file-state"))


def test_pg_backend_round_trips_state_without_sidecar_files(pg_db, tmp_path):
    state = tmp_path / "state"
    state.mkdir()
    backend = _resolve_backend(_namespace(state, db=pg_db))
    assert isinstance(backend, PgGatewayStateBackend)
    assert backend.is_pg is True

    catalogue = {"L-demo-1": {"points": 1, "generated": False}}
    jobs = {"L-demo-1": {"state": "pending", "updated": 4.0}}
    backend.save_catalogue(catalogue)
    backend.save_first_seen({"L-demo-1": 5.0})
    backend.save_public_detail("L-demo-1", {"statement": "demo"})
    backend.save_jobs(jobs)
    retry_at = time.time() + 3600
    backend.save_retry_at(retry_at)

    assert backend.read_catalogue() == catalogue
    assert backend.read_first_seen() == {"L-demo-1": 5.0}
    assert backend.read_public_detail("L-demo-1") == {"statement": "demo"}
    assert backend.read_jobs() == jobs
    assert backend.read_retry_at() == pytest.approx(retry_at)
    # Zero sidecars: no catalogue.json / jobs.json / public-details/ / host.json.
    assert list(state.iterdir()) == []


@posix_only
def test_cli_once_with_database_selects_pg_and_leaves_no_sidecars(pg_db, tmp_path, monkeypatch):
    monkeypatch.setenv("PROOFMESH_DATABASE_URL", pg_db.dsn)
    monkeypatch.setenv("PROOFMESH_DB_SCHEMA", pg_db.schema)
    monkeypatch.setenv("PROOFMESH_TOKEN", "test-token")
    monkeypatch.setattr(
        goldbach_gateway,
        "FileGatewayStateBackend",
        lambda *_args, **_kwargs: pytest.fail("a configured DSN must never select the file backend"),
    )
    repo = tmp_path / "repo"
    repo.mkdir()
    state = tmp_path / "state"

    with pytest.raises(GatewayError, match="sync first"):
        main(_argv("once", state, repo))

    # Only the process lock lives in the state directory; every state record is in PG.
    assert [path.name for path in state.iterdir()] == ["gateway.lock"]


def test_pg_outbox_and_sync_state_survive_a_reopened_connection(pg_db):
    backend = PgGatewayStateBackend(pg_db)
    entry, created = backend.outbox.enqueue_intent("submit", "L-demo-2", artifact_sha256="a" * 64, now=2.0)
    assert created is True
    retry_at = time.time() + 7200
    backend.save_retry_at(retry_at)
    backend.sync_state.record_sync_run("full", checked=7, now=3.0)

    with closing(ProofMeshDB(pg_db.dsn, schema=pg_db.schema)) as reopened_db:
        reopened = PgGatewayStateBackend(reopened_db)
        stored = reopened.outbox.get(entry["idempotency_key"])
        assert stored is not None
        assert stored["submission_uuid"] == entry["submission_uuid"]
        assert stored["state"] == OutboxState.PENDING.value
        assert reopened.read_retry_at() == pytest.approx(retry_at)
        snapshot = reopened.sync_state.snapshot()
        assert snapshot["last_full_sync_at"] == 3.0
        assert snapshot["full_sync_runs"] == 1


def test_pg_gateway_and_host_sync_cursors_are_independent_after_reopen(pg_db, tmp_path, monkeypatch):
    now = time.time()
    old_full_at = now - 400
    old_priority_at = now - 380
    legacy = GoldbachSyncStateStore(pg_db, setting_name="goldbach_sync_state")
    legacy.record_sync_run("full", now=now)
    legacy.set_retry_after(now + 3600)
    legacy_state = legacy.snapshot()
    host_state = GoldbachSyncStateStore(pg_db)
    gateway = PgGatewayStateBackend(pg_db)

    tool = tmp_path / "goldbach.py"
    tool.touch()
    service = SimpleNamespace(db=pg_db)
    config = {"owner": "operator", "tool": tool, "targets": []}
    args = _namespace(tmp_path, db=pg_db)
    monkeypatch.setattr(goldbach_sync, "official", lambda *_args: '{"gaps":[]}')
    monkeypatch.setattr(goldbach_gateway, "request_json", lambda *_args: {})
    monkeypatch.setattr(goldbach_gateway, "catalogue_items", lambda *_args: {})

    assert goldbach_sync.run_two_tier_tick(service, config, now=old_full_at)["tier"] == "full"
    assert goldbach_sync.run_two_tier_tick(service, config, now=old_priority_at)["tier"] == "priority"
    assert gateway.sync_state.snapshot()["last_full_sync_at"] == 0
    assert gateway.sync_state.snapshot()["last_priority_sync_at"] == 0

    host_state.set_retry_after(now + 300)
    assert goldbach_gateway.sync(args) == 0
    assert goldbach_gateway.sync_priority(args, now=now + 5)["tier"] == "priority"
    gateway_state = gateway.sync_state.snapshot()
    assert gateway_state["last_full_sync_at"] >= now
    assert gateway_state["last_priority_sync_at"] == now + 5
    assert host_state.snapshot()["last_full_sync_at"] == old_full_at
    assert host_state.snapshot()["last_priority_sync_at"] == old_priority_at
    assert host_state.get_retry_after() == now + 300

    gateway.save_retry_at(now + 600)
    host_state.clear_retry_after()
    assert goldbach_sync.run_two_tier_tick(service, config, now=now + 10)["tier"] == "full"
    with pytest.raises(goldbach_gateway.CatalogueDeferred):
        goldbach_gateway.sync_priority(args, now=now + 10)
    assert gateway.read_retry_at() == now + 600
    host_state.set_retry_after(now + 700)
    gateway.clear_retry_at()
    assert host_state.get_retry_after() == now + 700
    assert legacy.snapshot() == legacy_state

    with closing(ProofMeshDB(pg_db.dsn, schema=pg_db.schema)) as reopened:
        gateway = PgGatewayStateBackend(reopened)
        host_state = GoldbachSyncStateStore(reopened)
        snapshot = gateway.sync_state.snapshot()
        assert snapshot["last_full_sync_at"] == gateway_state["last_full_sync_at"]
        assert snapshot["last_priority_sync_at"] == gateway_state["last_priority_sync_at"]
        assert gateway.read_retry_at() is None
        assert host_state.get_retry_after() == now + 700
        assert host_state.snapshot()["last_full_sync_at"] == now + 10
        assert host_state.snapshot()["last_priority_sync_at"] == old_priority_at
        settings = SimpleNamespace(service=SimpleNamespace(db=reopened))
        assert gateway_priority_snapshot(settings)["sync_state"] == snapshot


@posix_only
def test_pg_gateway_run_respects_priority_interval_after_restart(pg_db, tmp_path, monkeypatch):
    backend = PgGatewayStateBackend(pg_db)
    backend.save_catalogue({})
    now = time.time()
    backend.sync_state.record_sync_run("full", now=now)
    backend.sync_state.record_sync_run("priority", now=now)
    monkeypatch.setenv("PROOFMESH_DATABASE_URL", pg_db.dsn)
    monkeypatch.setenv("PROOFMESH_DB_SCHEMA", pg_db.schema)
    monkeypatch.setenv("PROOFMESH_TOKEN", "test-token")

    def unexpected_sync(_args):
        pytest.fail("a restarted gateway must honor the stored sync interval")

    class TickFinished(Exception):
        pass

    def finish_tick(_args):
        raise TickFinished

    monkeypatch.setattr(goldbach_gateway, "sync", unexpected_sync)
    monkeypatch.setattr(goldbach_gateway, "sync_priority", unexpected_sync)
    monkeypatch.setattr(goldbach_gateway, "Gateway", finish_tick)
    repo = tmp_path / "repo"
    repo.mkdir()

    with pytest.raises(TickFinished):
        main(_argv("run", tmp_path / "state", repo, "--priority-sync-interval", "3600"))
