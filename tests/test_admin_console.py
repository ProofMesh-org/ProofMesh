"""The console uses the same Host authority and effective settings as ordinary clients."""

import json
import os
import secrets
from concurrent.futures import ThreadPoolExecutor

from proofmesh.verifier_pool import RemoteVerifier
from suite_helpers import mock_service
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


SETTINGS = "/api/admin/settings"
OVERVIEW = "/api/admin/overview"


def change(value, expected=80, key="planner_priority_cap"):
    return dict(key=key, expected=expected, value=value)


def test_admin_boundary_and_projection(tmp_path):
    keys, tokens = roster(lead="admin", owner="planner", gpu="verifier", peer="prover")
    host = secrets.token_urlsafe()
    with mock_service(tmp_path / "team.db") as service:
        with team_server(service) as base:
            for endpoint, data in [(SETTINGS, None), (OVERVIEW, None), (SETTINGS, change(40))]:
                assert request(base, endpoint, data)[0] == 403
        with team_server(service, tokens, token=host, public_dashboard=True) as base:
            assert http(base, "/admin")[0] == 200
            for endpoint, data in [(SETTINGS, None), (OVERVIEW, None), (SETTINGS, change(40))]:
                assert request(base, endpoint, data)[0] == 401
                assert request(base, endpoint, data, keys["lead"], origin="https://other.invalid")[0] == 403
                for member in ("owner", "gpu", "peer"):
                    assert request(base, endpoint, data, keys[member])[0] == 403
            for admin in (host, keys["lead"]):
                status, report = request(base, OVERVIEW, token=admin)
                assert status == 200
                serialized = json.dumps(report)
                assert all(secret not in serialized for secret in [*tokens, host, str(tmp_path)])
                assert "recent_activity" not in report["live"] and "tasks_summary" not in report["live"]
                assert report["live"]["online"]["planners"] == 0
                assert not report["config"]["persistent"]


def test_live_policy_compare_and_set_and_restore(tmp_path, monkeypatch):
    monkeypatch.setenv("PROOFMESH_PLANNER_PRIORITY_CAP", "80")
    keys, tokens = roster(lead="admin", owner="planner")
    with mock_service(tmp_path / "team.db") as service, team_server(service, tokens) as base:
        def post(data):
            return request(base, SETTINGS, data, keys["lead"])[0]
        for data in (change(True), change(0), change(101), change(None, key="unsafe_host_l1"),
                     change(2.5), change(float("nan")), change(50, expected=True), [], {**change(5), "extra": 0}):
            assert post(data) == 400
        with ThreadPoolExecutor(2) as pool:
            assert sorted(pool.map(post, [change(40), change(41)])) == [200, 409]
        assert request(base, "/api/tasks", task("testCap", priority=42), keys["owner"])[0] == 403
        assert post(change(None, expected=service.planner_priority_cap)) == 200
        assert request(base, "/api/tasks", task("testCap", priority=42), keys["owner"])[0] == 201


def test_restart_cache_invalidation_and_persist_failure(tmp_path):
    path = tmp_path / "admin.json"
    options = dict(admin_settings_file=path, public_dashboard=True, public_live_cache_seconds=30)
    keys, tokens = roster(lead="admin")
    cache = "public_live_cache_seconds"
    with mock_service(tmp_path / "team.db") as service, team_server(service, tokens, **options) as base:
        assert not request(base, "/api/cluster/live")[1]["tasks_summary"]
        service.create_task(**task("toy"))
        assert not request(base, "/api/cluster/live")[1]["tasks_summary"]
        assert request(base, SETTINGS, change(2.5, 30, cache), keys["lead"])[0] == 200
        assert request(base, "/api/cluster/live")[1]["tasks_summary"]
        assert json.loads(path.read_text()) == {cache: 2.5}
        if os.name == "posix":
            assert not path.stat().st_mode & 0o077
    with mock_service(tmp_path / "team.db") as service:
        service.verifier = RemoteVerifier(service.db, "mock")
        service.verifier.record_heartbeat("test-worker", trusted=True, backend="mock", max_concurrency=2)
        with team_server(service, tokens, **options) as base:
            report = request(base, OVERVIEW, token=keys["lead"])[1]
            control = next(c for c in report["config"]["controls"] if c["key"] == cache)
            assert (control["value"], control["startup"], control["overridden"]) == (2.5, 30, True)
            assert report["live"]["online"]["verifiers"]["verifier_mode"] == "remote"
            worker, = report["live"]["workers"]
            assert worker["worker_id"] == "test-worker" and worker["max_concurrency"] == 2
            assert "capabilities" not in worker
            assert request(base, SETTINGS, change(0, 3, "affinity_grace_seconds"), keys["lead"])[0] == 200
            assert service.verifier.affinity_grace_seconds == 0
            assert request(base, SETTINGS, change(None, 0, "affinity_grace_seconds"), keys["lead"])[0] == 200
            assert request(base, SETTINGS, change(None, 2.5, cache), keys["lead"])[0] == 200
            assert json.loads(path.read_text()) == {}
            # Simulate a volume becoming unwritable: replacing a directory fails even when running as root.
            path.rename(tmp_path / "saved.json")
            path.mkdir()
            assert request(base, SETTINGS, change(5, 30, cache), keys["lead"])[0] == 503
            config = request(base, SETTINGS, token=keys["lead"])[1]
            assert next(c["value"] for c in config["controls"] if c["key"] == cache) == 30
