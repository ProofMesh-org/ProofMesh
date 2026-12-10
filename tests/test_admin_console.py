"""The console uses the same Host authority and effective settings as ordinary clients."""

import json
import os
import secrets
from concurrent.futures import ThreadPoolExecutor

import pytest

from proofmesh.server import host_parser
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
            assert request(base, "/admin")[0] == 404
            assert http(base, "/api/runtime")[0] == 200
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
                assert report["config"]["persistent"]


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


def test_model_tier_edits_preserve_only_glob_precedence(tmp_path):
    keys, tokens = roster(lead="admin")
    key = "tier_overrides"
    with mock_service(tmp_path / "tiers.db") as service, team_server(service, tokens) as base:
        def post(value, expected):
            return request(base, SETTINGS, change(value, expected, key), keys["lead"])[0]

        initial = {"tenant-*": "B", "42": "S", "tenant-?": "C"}
        assert post(initial, {}) == 200
        browser_order = {"42": "S", "tenant-*": "B", "tenant-?": "C"}
        edited = {**browser_order, "42": "A"}
        assert post(edited, browser_order) == 200
        reversed_globs = {"42": "A", "tenant-?": "C", "tenant-*": "B"}
        assert post(None, reversed_globs) == 409
        assert post(None, edited) == 200


def test_host_token_sources(monkeypatch, tmp_path):
    from proofmesh.server import host_parser, host_token

    monkeypatch.setenv("PROOFMESH_TOKEN", "invalid\tvalue")
    parser = host_parser()
    with pytest.raises(ValueError, match="printable ASCII"):
        host_token(parser.parse_args([]))
    with pytest.raises(ValueError, match="printable ASCII"):
        host_token(parser.parse_args(["--token", " trailing "]))
    token = "-" + secrets.token_urlsafe()
    assert host_token(parser.parse_args(parser.bind_token_argument(["--token", token]))) == token
    path = tmp_path / "host-token"
    path.write_text(token + "\n")
    assert host_token(parser.parse_args(["--host-token-file", str(path)])) == token
    for option in ("--public-dashboard", "--public-dash", "--max-con", "--lease-tt=120"):
        with pytest.raises(SystemExit):
            parser.bind_token_argument(["--token", option])
        assert host_token(parser.parse_args(parser.bind_token_argument(["--token=" + option]))) == option


@pytest.mark.parametrize("roster", ["{", "[]", json.dumps({"demo": {"role": "invalid"}})])
def test_invalid_roster_rejected_before_opening_database(tmp_path, monkeypatch, roster):
    from proofmesh import server

    path = tmp_path / "members.json"
    path.write_text(roster)
    path.chmod(0o600)
    monkeypatch.setattr(server, "ProofMeshDB", lambda *a, **kw: pytest.fail("opened DB before validating roster"))
    with pytest.raises(SystemExit):
        server.main(["--tokens-file", str(path), "--db", str(tmp_path / "existing.db")])


def test_restart_cache_invalidation_and_persist_failure(tmp_path):
    path = tmp_path / "admin.json"
    path.write_text(json.dumps({"advanced_worker_overrides": {"lead:test-worker": True}}))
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


def test_deployment_reload_through_running_listener(tmp_path, monkeypatch):
    import signal
    import socket
    import threading
    import time

    from proofmesh import server

    args_file = tmp_path / "host.args"
    initial_token = "-" + secrets.token_urlsafe()
    args_file.write_text(f"--lease-ttl\n90\n--token\n{initial_token}\n")
    args_file.chmod(0o600)
    rotated_token = secrets.token_urlsafe()
    serve = server.ProofMeshHTTPServer.serve_forever

    def exercise(host):
        base = f"http://127.0.0.1:{host.server_port}"
        thread = threading.Thread(target=serve, args=(host, 0.01))
        thread.start()

        def wait_status(expected):
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if host.reload_status == expected and not host.reload_requested:
                    return
                time.sleep(0.01)
            raise AssertionError(f"reload status: {host.reload_status}")

        try:
            assert request(base, "/api/admin/reload", {})[0] == 401
            assert request(base, SETTINGS, change(True, False, "metacognition_enabled"), initial_token)[0] == 200
            initial_connection = host.service.db.conn
            args_file.write_text("--lease-ttl\n90\n--token\n误输入\n", encoding="utf-8")
            assert request(base, OVERVIEW, token=initial_token)[0] == 200
            interim = "--" + secrets.token_urlsafe()
            args_file.write_text(f"--lease-ttl\n90\n--token\n{interim}\n")
            assert request(base, OVERVIEW, token=initial_token)[0] == 401
            assert request(base, OVERVIEW, token=interim)[0] == 200
            assert host.reload_status == "startup"
            args_file.write_text("--lease-ttl\n120\n--public-dashboard\n--l1-timeout\n45\n"
                                 f"--verifier-mode\nremote\n--token\n{rotated_token}\n")
            rejecting = threading.Event()
            release_poll = threading.Event()
            reply = server.Handler.reply

            def slow_poll(handler, status, *args, **kwargs):
                if handler.path == "/rejected" and status == 503:
                    rejecting.set()
                    assert release_poll.wait(timeout=5)
                return reply(handler, status, *args, **kwargs)

            monkeypatch.setattr(server.Handler, "reply", slow_poll)
            with socket.create_connection(host.server_address, timeout=5) as held:
                held.sendall(b"GET /api/health HTTP/1.0\r\n")
                assert request(base, "/api/admin/reload", {}, interim)[0] == 202
                assert host.service.db.lease_ttl == 90
                status, pending = request(base, OVERVIEW, token=interim)
                assert status == 503 and pending["reload_status"] == "pending"
                with socket.create_connection(host.server_address, timeout=5) as poll:
                    poll.sendall(b"GET /rejected HTTP/1.0\r\n\r\n")
                    try:
                        assert rejecting.wait(timeout=5)
                        held.sendall(b"\r\n")
                        assert b"503" in held.recv(128)
                        while held.recv(8192):
                            pass
                        deadline = time.monotonic() + 3
                        while time.monotonic() < deadline:
                            with host.activity_lock:
                                if host.drain_cohort == set():
                                    break
                            time.sleep(0.01)
                        # A slow rejection is still unwinding. A fresh socket must receive
                        # 503 before it even sends headers, without starting another handler.
                        with socket.create_connection(host.server_address, timeout=5) as new:
                            assert b"503" in new.recv(128)
                    finally:
                        release_poll.set()
            wait_status("applied")
            assert host.service.db.conn is initial_connection
            assert request(base, OVERVIEW, token=interim)[0] == 401
            status, report = request(base, OVERVIEW, token=rotated_token)
            assert status == 200 and report["config"]["metacognition"]
            assert host.service.verifier.mode == "remote" and host.worker_reserve == 4
            assert host.service.db.lease_ttl == 120 and host.service.verifier.l1_timeout == 45
            assert request(base, "/api/cluster/live")[0] == 200

            previous = host.runtime
            args_file.write_text("--lease-ttl\n0\n")
            if hasattr(signal, "SIGHUP"):
                signal.raise_signal(signal.SIGHUP)
            else:
                assert request(base, "/api/admin/reload", {}, rotated_token)[0] == 202
            wait_status("rejected")
            assert host.runtime is previous
            assert request(base, OVERVIEW, token=rotated_token)[0] == 200
        finally:
            host.shutdown()
            thread.join()

    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", exercise)
    server.main(["--host-args-file", str(args_file), "--port", "0", "--db", str(tmp_path / "host.db"),
                 "--no-auto-discover", "--verifier-backend", "mock"])


def test_live_limits_tiers_and_rotation_with_open_connection(tmp_path, monkeypatch):
    import socket
    import threading
    import time

    from proofmesh import server

    host_file = tmp_path / "host-token"
    members = tmp_path / "members.json"
    tiers = tmp_path / "tiers.json"
    args_file = tmp_path / "host.args"
    config = tmp_path / "verifier.json"
    first, second, peer, replacement = (secrets.token_urlsafe() for _ in range(4))
    host_file.write_text(first)
    members.write_text(json.dumps({peer: {"role": "prover", "member_id": "peer"}}))
    tiers.write_text('{"example-model":"B"}')
    args_file.write_text("--max-connections\n8\n")
    config.write_text('{"max_concurrency":1}')
    for path in (host_file, members, args_file, config):
        path.chmod(0o600)
    serve = server.ProofMeshHTTPServer.serve_forever

    def exercise(host):
        base = f"http://127.0.0.1:{host.server_port}"
        runtime = host.runtime
        slots = host.service.verifier._compile_slots
        thread = threading.Thread(target=serve, args=(host, 0.02))
        thread.start()
        try:
            with socket.create_connection(host.server_address, timeout=5) as held, slots:
                held.sendall(b"GET /api/runtime HTTP/1.0\r\n")
                endpoint = "/api/models/tiers?model_id=example-model"
                assert request(base, endpoint, token=peer)[1]["classification"]["tier"] == "B"
                tiers.write_text('{"example-model":"A"}')
                assert request(base, endpoint, token=peer)[1]["classification"]["tier"] == "A"
                assert request(base, SETTINGS, change({"example-model": "C"}, {"example-model": "A"},
                                                       "tier_overrides"), first)[0] == 200
                tiers.write_text('{"example-model":"S"}')
                assert request(base, endpoint, token=peer)[1]["classification"]["tier"] == "C"
                assert request(base, SETTINGS, change(None, {"example-model": "C"}, "tier_overrides"), first)[0] == 200
                assert request(base, endpoint, token=peer)[1]["classification"]["tier"] == "S"
                members.write_text(json.dumps({replacement: {"role": "prover", "member_id": "peer"}}))
                assert request(base, "/api/health", token=peer)[0] == 401
                assert request(base, "/api/health", token=replacement)[0] == 200
                members.write_text("{")
                host_file.write_text(second)
                assert request(base, OVERVIEW, token=first)[0] == 200
                members.write_text(json.dumps({replacement: {"role": "prover", "member_id": "peer"}}))
                assert request(base, OVERVIEW, token=first)[0] == 401
                assert request(base, OVERVIEW, token=second)[0] == 200
                members.write_text("{}")
                assert request(base, "/api/health", token=replacement)[0] == 401
                assert request(base, OVERVIEW, token=second)[0] == 200
                config.write_text("{")
                args_file.write_text("--max-connections\n2\n")
                assert request(base, OVERVIEW, token=second)[0] == 200
                assert host.max_connections == 8
                assert not slots.acquire(blocking=False)
                with ThreadPoolExecutor(1) as pool:
                    waiting = pool.submit(slots.acquire)
                    try:
                        config.write_text('{"max_concurrency":2}')
                        assert request(base, OVERVIEW, token=second)[0] == 200
                        assert waiting.result(timeout=3)
                    finally:
                        if not waiting.done():
                            slots.resize(2)
                deadline = time.monotonic() + 5
                while host.max_connections != 2 and time.monotonic() < deadline:
                    time.sleep(0.02)
                assert host.max_connections == 2
                try:
                    def wait_for_settings_request_to_finish():
                        # The response can arrive before the handler releases its connection.
                        deadline = time.monotonic() + 5
                        while host.connections.active > 1 and time.monotonic() < deadline:
                            time.sleep(0.01)
                        assert host.connections.active == 1  # only the held request

                    for key in ("max_concurrency", "max_connections"):
                        wait_for_settings_request_to_finish()
                        assert request(base, SETTINGS, change(1, 2, key), second)[0] == 200
                    wait_for_settings_request_to_finish()
                    with socket.create_connection(host.server_address, timeout=5) as excess:
                        assert b"503 Service Unavailable" in excess.recv(512)
                    assert not slots.acquire(blocking=False)
                finally:
                    slots.release()
                assert not slots.acquire(blocking=False)
                held.sendall(b"\r\n")
                assert b"200 OK" in held.recv(1024)
                while held.recv(8192):
                    pass
            assert slots.acquire(blocking=False)
            slots.release()
            args_file.write_text("--max-connections\n2\n--no-planner-can-create-tasks\n--replan-approval\nnone\n"
                                 "--exploration-approval\nplanner\n")
            assert request(base, OVERVIEW, token=second)[0] == 200
            assert not host.service.planner_can_create_tasks
            assert host.service.replan_approval == "none" and host.service.exploration_approval == "planner"
            assert host.runtime is runtime and host.reload_status == "startup"
        finally:
            host.shutdown()
            thread.join()

    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", exercise)
    server.main(["--db", str(tmp_path / "host.db"), "--port", "0", "--no-auto-discover",
                 "--verifier-backend", "mock", "--host-token-file", str(host_file), "--tokens-file", str(members),
                 "--model-tiers-file", str(tiers), "--host-args-file", str(args_file), "--config", str(config)])


def test_transient_database_error_retries_same_file(tmp_path, monkeypatch, caplog):
    from types import SimpleNamespace

    from proofmesh import server
    from proofmesh.pg import DBOperationalError

    path = tmp_path / "settings"
    path.write_text("new")
    now = 0
    available = False
    applied = []

    def apply():
        if not available:
            raise DBOperationalError("temporarily unavailable")
        applied.append(path.read_text())

    monkeypatch.setattr(server, "time", SimpleNamespace(monotonic=lambda: now))
    watched = server.WatchedFile(path, apply)
    watched.refresh()
    now += 2
    watched.refresh()
    available = True
    now += 2
    watched.refresh()
    watched.refresh()
    assert applied == ["new"]
    assert len([r for r in caplog.records if "change rejected" in r.message]) == 1


def test_live_planner_permissions_and_approval_settings(tmp_path):
    path = tmp_path / "settings.json"
    path.write_text(json.dumps({"planner_can_approve_replan": True}))
    keys, tokens = roster(lead="admin", owner="planner")

    # /api/health 是跨仓客户端读取 Host 审批口径的唯一入口（BRK-5）：默认 host 模式下不得出现
    # planner_can_approve_replan，planner 模式下必须是新键，且旧键 allow_agent_approve_replan
    # 在任何模式下都不许作为别名出现。
    def host_health(planner_can_approve_replan):
        with mock_service(tmp_path / f"health-{planner_can_approve_replan}.db") as service:
            with team_server(service, tokens, planner_can_approve_replan=planner_can_approve_replan) as host:
                status, health = request(host, "/api/health", token=keys["lead"])
                assert status == 200
                return health

    assert host_parser().parse_args(["--planner-can-approve-replan"]).planner_can_approve_replan is True
    default_health = host_health(None)
    assert "planner_can_approve_replan" not in default_health
    assert "allow_agent_approve_replan" not in default_health
    assert "allow_planner_adopt" not in default_health
    planner_health = host_health(True)
    assert planner_health["planner_can_approve_replan"] is True
    assert "allow_agent_approve_replan" not in planner_health
    assert planner_health["allow_planner_adopt"] is True

    with mock_service(tmp_path / "team.db") as svc, team_server(svc, tokens, admin_settings_file=path) as base:
        def update(key, expected, value):
            assert request(base, SETTINGS, change(value, expected, key), keys["lead"])[0] == 200

        def planner_tools():
            reply = request(base, "/mcp", dict(jsonrpc="2.0", id=1, method="tools/list"), keys["owner"])
            return {tool["name"] for tool in reply[1]["result"]["tools"]}

        assert svc.replan_approval == svc.exploration_approval == "planner"
        update("replan_approval", "planner", "host")
        assert "review_replan_proposal" not in planner_tools() and svc.exploration_approval == "planner"
        update("planner_can_create_tasks", True, False)
        assert "create_task" not in planner_tools()
        assert request(base, "/api/tasks", task("held"), keys["owner"])[0] == 403
        assert request(base, "/api/tasks", task("adminTask"), keys["lead"])[0] == 201
        update("planner_can_create_tasks", False, None)
        assert "create_task" in planner_tools()
        update("exploration_access", "host", "none")
        assert request(base, "/api/tasks", task("automatic"), keys["owner"])[1]["exploration"]["enabled"]
        update("exploration_access", "none", "planner")
        assert request(base, "/api/tasks/automatic/policy", {"exploration_enabled": False}, keys["owner"])[0] == 200
        update("exploration_access", "planner", "host")
        assert request(base, "/api/tasks/automatic/policy", {"exploration_enabled": True}, keys["owner"])[0] == 403


def test_retired_approval_setting_key_is_rejected(tmp_path):
    from contextlib import closing
    from threading import Lock
    from types import SimpleNamespace

    from proofmesh.admin import AdminSettings
    from proofmesh.db import ProofMeshDB
    from proofmesh.service import ProofMeshService
    from proofmesh.verifier import Verifier

    path = tmp_path / "settings.json"
    path.write_text(json.dumps({"allow_agent_approve_replan": True}))
    with closing(ProofMeshDB(tmp_path / "board")) as db:
        service = ProofMeshService(db, Verifier("mock"))
        server = SimpleNamespace(public_live_cache_seconds=0, max_connections=64,
                                 _public_live_lock=Lock(), _public_live_expires=0)
        with pytest.raises(ValueError, match="未知配置项"):
            AdminSettings(server, service, path)


def test_worker_callbacks_after_connection_limit_shrinks(tmp_path, monkeypatch):
    from threading import Barrier, Event

    arrived, finish = Barrier(6), Event()
    keys, tokens = roster(lead="admin", gpu="verifier")

    def hold(*args, **kwargs):
        arrived.wait(timeout=10)
        assert finish.wait(timeout=10)
        return {}

    with mock_service(tmp_path / "team.db") as service:
        service.verifier = RemoteVerifier(service.db, "mock")
        monkeypatch.setattr(service, "get_model_tiers", hold)
        with team_server(service, tokens, max_connections=6) as base, ThreadPoolExecutor(5) as pool:
            waiting = [pool.submit(request, base, "/api/models/tiers", None, keys["lead"]) for _ in range(5)]
            try:
                arrived.wait(timeout=10)
                assert request(base, SETTINGS, change(1, 6, "max_connections"), keys["lead"])[0] == 200
                assert request(base, "/api/verifiers/heartbeat", {"worker_id": "gpu", "backend": "mock",
                               "max_concurrency": 1}, keys["gpu"])[0] == 200
            finally:
                finish.set()
            assert all(f.result()[0] == 200 for f in waiting)


def test_member_policy_file_and_update_share_normalization(tmp_path):
    keys, tokens = roster(lead="admin", bob="prover")
    path = tmp_path / "settings.json"
    path.write_text(json.dumps({"member_tier_overrides": {"bob": {"STEP-5": "A"}}}))
    tiers = "/api/models/tiers?model_id=step-5"
    with mock_service(tmp_path / "team.db") as svc, team_server(
            svc, tokens, admin_settings_file=path, public_dashboard=True) as base:
        assert request(base, tiers)[1]["classification"]["tier"] == "U"
        assert request(base, tiers, token=keys["bob"])[1]["classification"]["tier"] == "A"
        result = request(base, SETTINGS, change({"bob": {"STEP-5": "B"}}, {"bob": {"step-5": "A"}},
                                                "member_tier_overrides"), keys["lead"])
        assert result[0] == 200
        assert request(base, "/api/dispatch/queue?model_id=step-5", token=keys["bob"])[1]["caller_tier"] == "B"


def test_default_pg_settings_conflict_across_hosts(tmp_path):
    keys, tokens = roster(operator="admin")
    path = tmp_path / "shared.db"
    with mock_service(path) as first, mock_service(path) as second:
        with team_server(first, tokens) as a, team_server(second, tokens) as b:
            token = keys["operator"]
            cfg = request(b, SETTINGS, token=token)[1]
            control = next(c for c in cfg["controls"] if c["key"] == "planner_priority_cap")
            update = dict(change(41, control["value"]), expected_version=cfg["version"])
            assert request(a, SETTINGS, update, token)[0] == 200
            assert request(b, SETTINGS, update, token)[0] == 409
            current = request(b, SETTINGS, token=token)[1]
            assert current["version"] == cfg["version"] + 1
            assert second.planner_priority_cap == 41
    with mock_service(path) as reopened, team_server(reopened, tokens):
        assert reopened.planner_priority_cap == 41


def test_certificate_queue_and_submit_format_follow_admission_not_a_goldbach_flag(tmp_path):
    """P2-1: the console must gate KProof on the live certificate queue.

    The flag it used to read (``AdmissionPolicy.goldbach``) was removed, so the
    "admission + certificate queue enabled -> KProof selectable" path has to come
    from the queue itself; the per-Worker "advanced authorization" entry is gone
    because the member ``trusted_verifier`` role plus the tier probes decide it.
    """
    from contextlib import closing
    from threading import Lock
    from types import SimpleNamespace

    from proofmesh.admin import AdminSettings
    from proofmesh.db import ProofMeshDB
    from proofmesh.service import ProofMeshService

    policy = tmp_path / "admission.json"
    policy.write_text(json.dumps({
        "baseline": {"project_revision": "c" * 40, "lean_toolchain": "leanprover/lean4:v4.36.0",
                     "lake_manifest_sha256": "d" * 64},
        "probes": {"project": ["Mathlib"]},
        "session_seconds": 3600,
    }), encoding="utf-8")
    with closing(ProofMeshDB(tmp_path / "board")) as db:
        pool = RemoteVerifier(db, "lean", admission_policy=policy)
        service = ProofMeshService(db, pool)
        server = SimpleNamespace(public_live_cache_seconds=0, max_connections=64,
                                 _public_live_lock=Lock(), _public_live_expires=0)
        settings = AdminSettings(server, service)
        assert "advanced_worker_overrides" not in settings.owners
        assert settings.certificates_enabled is True
        # No Goldbach flag anywhere: the queue being live is the whole gate.
        assert settings.validate("goldbach_submit_format", "kproof") == "kproof"
        with pytest.raises(ValueError, match="无效配置项"):
            settings.update({"key": "advanced_worker_overrides", "value": True, "expected": False}, "admin")

        pool.certificates = None
        assert settings.certificates_enabled is False
        with pytest.raises(ValueError, match="KProof"):
            settings.validate("goldbach_submit_format", "kproof")
