"""Regression coverage for issue #253: DBError mapping on the HTTP surface."""

import threading
import time
import urllib.error
from contextlib import contextmanager

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import seed_demo
from proofmesh.pg import DBOperationalError
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from test_mcp_and_merger import http, rpc


@contextmanager
def locked_server(tmp_path, *, token=None, tokens=None):
    db = ProofMeshDB(tmp_path / "issue253.sqlite3", lease_ttl=10)
    try:
        service = ProofMeshService(db, Verifier("mock"))
        seed_demo(service)
        with ProofMeshHTTPServer(("127.0.0.1", 0), service, token, tokens=tokens) as server:
            worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            worker.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}", server
            finally:
                server.shutdown()
                worker.join()
    finally:
        db.close()


def patch_locked(monkeypatch):
    """Write transactions from here on raise like a SQLite write-lock timeout.

    Reads keep working: the production failure mode is cross-process write-lock
    contention, and WAL readers do not block on it.
    """
    real = ProofMeshDB.transaction

    def locked(self, *, write=True):
        if write:
            raise DBOperationalError("database is locked")
        return real(self, write=write)

    monkeypatch.setattr(ProofMeshDB, "transaction", locked)


def test_mcp_tool_call_maps_db_busy_to_503(tmp_path, monkeypatch):
    # The HTTP transport maps database contention to a retryable response.
    with locked_server(tmp_path, tokens={"member-token": {"role": "prover", "member_id": "w1"}}) as (base, _):
        patch_locked(monkeypatch)
        with pytest.raises(urllib.error.HTTPError) as exc:
            http(base, "/mcp",
                 rpc("tools/call", {"name": "list_global_notices", "arguments": {}}),
                 token="member-token")
        assert exc.value.code == 503
        assert b"database is locked" in exc.value.read()


def test_rest_post_maps_db_busy_to_503(tmp_path, monkeypatch):
    with locked_server(tmp_path, tokens={"admin-token": {"role": "admin", "member_id": "ops"}}) as (base, _):
        patch_locked(monkeypatch)
        with pytest.raises(urllib.error.HTTPError) as exc:
            http(base, "/api/admin/notices", {"request_key": "k1", "body": "hello"}, token="admin-token")
        assert exc.value.code == 503
        assert b"database is locked" in exc.value.read()


def test_rest_get_maps_db_busy_to_503(tmp_path, monkeypatch):
    with locked_server(tmp_path, token="host-token") as (base, _):
        patch_locked(monkeypatch)
        with pytest.raises(urllib.error.HTTPError) as exc:
            http(base, "/api/dispatch/queue", token="host-token")
        assert exc.value.code == 503
        assert b"database is locked" in exc.value.read()


def test_reconciler_survives_locked_tick(tmp_path, monkeypatch):
    with locked_server(tmp_path) as (_base, server):
        patch_locked(monkeypatch)
        time.sleep(4.5)  # one locked reconciler tick (3s interval with lease_ttl=10)
        assert server.worker.is_alive()


def test_cluster_live_db_busy_maps_to_503(tmp_path, monkeypatch):
    # Reviewer repro for PR #254: GET /api/cluster/live calls get_cluster_live(),
    # which reclaims expired leases first. That route sits before the shared GET
    # tail handlers, so a locked database used to kill the handler thread instead
    # of returning a mapped 503.
    with locked_server(tmp_path, token="host-token") as (base, _):
        patch_locked(monkeypatch)
        with pytest.raises(urllib.error.HTTPError) as exc:
            http(base, "/api/cluster/live", token="host-token")
        assert exc.value.code == 503
        assert b"database is locked" in exc.value.read()
