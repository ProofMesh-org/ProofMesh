"""A truncated HTTP reply must not terminate the line-delimited MCP proxy."""

from contextlib import closing
import io
import json
import sys
from http.client import IncompleteRead
from types import SimpleNamespace
from urllib.error import HTTPError

import pytest

from proofmesh import mcp_stdio
from proofmesh.db import ProofMeshDB
from proofmesh.host_drain import MAINTENANCE_ERROR, maintenance_marker
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def test_truncated_remote_reply_preserves_following_request(monkeypatch):
    requests = [dict(jsonrpc="2.0", id=i, method="ping") for i in (1, 2)]
    source = io.BytesIO(b"".join((json.dumps(item) + "\n").encode() for item in requests))
    output = io.BytesIO()
    calls = []

    def remote(url, token, message):
        calls.append(message["id"])
        if message["id"] == 1:
            raise IncompleteRead(b'{"jsonrpc":', 30)
        return dict(jsonrpc="2.0", id=message["id"], result={"ok": True}), {"tools_hash": None}

    monkeypatch.setattr(mcp_stdio, "remote", remote)
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--url", "http://127.0.0.1:8765/mcp"])
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(source, encoding="utf-8"))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))

    mcp_stdio.main()

    replies = [json.loads(line) for line in output.getvalue().splitlines()]
    assert calls == [1, 2]  # The uncertain first request is never replayed.
    assert replies[0]["id"] == 1 and replies[0]["error"]["code"] == -32603
    assert "outcome unknown" in replies[0]["error"]["message"]
    assert replies[1] == dict(jsonrpc="2.0", id=2, result={"ok": True})


@pytest.mark.parametrize("body", [b'{"error":"connection limit reached"}', b"Service Unavailable"])
def test_other_unavailable_responses_are_not_upgrades(monkeypatch, body):
    def unavailable(request, timeout):
        raise HTTPError(request.full_url, 503, "Service Unavailable", {"Retry-After": "2"}, io.BytesIO(body))

    monkeypatch.setattr(mcp_stdio, "build_opener", lambda *handlers: SimpleNamespace(open=unavailable))
    with pytest.raises(HTTPError) as exc:
        mcp_stdio.remote("http://127.0.0.1/mcp", "fixture-token", {"jsonrpc": "2.0", "id": 1, "method": "ping"})
    assert exc.value.code == 503


def test_maintenance_unavailable_response_has_structured_rpc_error(monkeypatch):
    body = json.dumps({"error": MAINTENANCE_ERROR, "message": "Host is under maintenance."}).encode()

    def unavailable(request, timeout):
        raise HTTPError(request.full_url, 503, "Service Unavailable", {"Content-Length": str(len(body))},
                        io.BytesIO(body))

    monkeypatch.setattr(mcp_stdio, "build_opener", lambda *handlers: SimpleNamespace(open=unavailable))
    reply, meta = mcp_stdio.remote("http://127.0.0.1/mcp", "fixture-token",
                                   {"jsonrpc": "2.0", "id": 7, "method": "ping"})
    assert reply == {"jsonrpc": "2.0", "id": 7,
                     "error": {"code": -32012, "message": "Host is under maintenance.",
                               "data": {"error": MAINTENANCE_ERROR, "http_status": 503}}}
    assert meta["maintenance_refused"] is True


def test_local_stdio_maintenance_blocks_database_access(monkeypatch, tmp_path):
    path = tmp_path / "host.sqlite3"
    ProofMeshDB(path).close()
    marker = maintenance_marker(path)
    marker.touch()
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "ping"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "create_task", "arguments": {
                "task_id": "while_closed", "module_name": "Conjectures.Demo.Closed",
                "frozen_statement": "True", "imports": [], "root_node_id": "root"}}},
    ]
    source = io.BytesIO(b"".join((json.dumps(item) + "\n").encode() for item in requests))
    output = io.BytesIO()
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--db", str(path), "--verifier-backend", "mock"])
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(source, encoding="utf-8"))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))
    monkeypatch.setattr("proofmesh.db.ProofMeshDB", lambda _path: pytest.fail("maintenance opened the database"))

    mcp_stdio.main()

    replies = [json.loads(line) for line in output.getvalue().splitlines()]
    assert [reply["error"] for reply in replies] == [
        {"code": -32012, "message": "Host is under maintenance.", "data": {"error": MAINTENANCE_ERROR}},
        {"code": -32012, "message": "Host is under maintenance.", "data": {"error": MAINTENANCE_ERROR}},
    ]
    with closing(ProofMeshDB(path)) as db:
        assert db.conn.execute("SELECT count(*) FROM tasks").fetchone()[0] == 0


def test_local_stdio_does_not_auto_release_during_maintenance(monkeypatch, tmp_path):
    path = tmp_path / "host.sqlite3"
    with closing(ProofMeshDB(path)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task("Conjectures.Demo.EvenSumBound", "True", task_id="toy", root_node_id="root")
    claim = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "claim_node", "arguments": {"node_id": "root", "agent_id": "peer", "model_id": "gpt-5.4"}}}
    ping = {"jsonrpc": "2.0", "id": 2, "method": "ping"}

    def lines():
        yield (json.dumps(claim) + "\n").encode()
        maintenance_marker(path).touch()
        yield (json.dumps(ping) + "\n").encode()

    output = io.BytesIO()
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--db", str(path), "--verifier-backend", "mock", "--auto-release"])
    monkeypatch.setattr(sys, "stdin", SimpleNamespace(buffer=lines()))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))

    mcp_stdio.main()

    claimed, blocked = [json.loads(line) for line in output.getvalue().splitlines()]
    assert "result" in claimed
    assert blocked["error"]["data"]["error"] == MAINTENANCE_ERROR
    with closing(ProofMeshDB(path)) as db:
        assert tuple(db.conn.execute("SELECT status,claimed_by FROM nodes WHERE node_id='root'").fetchone()) == ("LEASED", "peer")


def test_maintenance_rejection_does_not_spend_remote_call_budget(monkeypatch):
    packet = {"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "verify_draft", "arguments": {}}}
    source = io.BytesIO(b"".join((json.dumps(dict(packet, id=i)) + "\n").encode() for i in (1, 2)))
    output = io.BytesIO()
    forwarded = []

    def remote(url, token, message):
        forwarded.append(message["id"])
        if message["id"] == 1:
            return (mcp_stdio.maintenance_error(message, http_status=503),
                    {"tools_hash": None, "maintenance_refused": True})
        return dict(jsonrpc="2.0", id=message["id"], result={"ok": True}), {"tools_hash": None}

    monkeypatch.setattr(mcp_stdio, "remote", remote)
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--url", "http://127.0.0.1/mcp", "--max-calls", "1"])
    monkeypatch.setenv("PROOFMESH_TOKEN", "fixture-token")
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(source, encoding="utf-8"))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))

    mcp_stdio.main()

    first, second = map(json.loads, output.getvalue().splitlines())
    assert first["error"]["code"] == -32012
    assert second == {"jsonrpc": "2.0", "id": 2, "result": {"ok": True}}
    assert forwarded == [1, 2]


def test_truncated_upgrade_notice_keeps_request_outcome_unknown(monkeypatch):
    body = json.dumps({"error": mcp_stdio.HOST_UPGRADE_MESSAGE}).encode()

    def truncated(request, timeout):
        raise HTTPError(request.full_url, 503, "Service Unavailable", {"Content-Length": str(len(body) + 5)},
                        io.BytesIO(body))

    monkeypatch.setattr(mcp_stdio, "build_opener", lambda *handlers: SimpleNamespace(open=truncated))
    with pytest.raises(IncompleteRead) as exc:
        mcp_stdio.remote("http://127.0.0.1/mcp", "fixture-token", {"jsonrpc": "2.0", "id": 1, "method": "ping"})
    assert exc.value.expected == 5


@pytest.mark.parametrize("failure", ["overloaded", "truncated", "rpc_error"])
def test_other_proxy_failures_still_spend_the_call(monkeypatch, failure):
    packet = {"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "verify_draft", "arguments": {}}}
    source = io.BytesIO(b"".join((json.dumps(dict(packet, id=i)) + "\n").encode() for i in (1, 2)))
    output = io.BytesIO()
    forwarded = []

    def remote(url, token, message):
        forwarded.append(message["id"])
        if failure == "overloaded":
            raise HTTPError(url, 503, "Service Unavailable", {}, None)
        if failure == "truncated":
            raise IncompleteRead(b"", 30)
        return mcp_stdio.error(message["id"], -32011, mcp_stdio.HOST_UPGRADE_MESSAGE), {"tools_hash": None}

    monkeypatch.setattr(mcp_stdio, "remote", remote)
    monkeypatch.setattr(sys, "argv", ["mcp_stdio", "--url", "http://127.0.0.1/mcp", "--max-calls", "1"])
    monkeypatch.setenv("PROOFMESH_TOKEN", "fixture-token")
    monkeypatch.setattr(sys, "stdin", io.TextIOWrapper(source, encoding="utf-8"))
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(output, encoding="utf-8"))
    mcp_stdio.main()
    first, retry = map(json.loads, output.getvalue().splitlines())
    assert first["error"]["code"] == (-32011 if failure == "rpc_error" else -32603)
    assert retry["error"]["code"] == -32010
    assert forwarded == [1]


def test_http_maintenance_returns_lightweight_html_for_web_and_json_for_api_mcp(tmp_path, capsys):
    """验证 #129：开启关站维护后，网页端返回极简低流量静态 503 HTML，MCP/API 返回结构化 503 JSON。"""
    from urllib.request import Request, urlopen
    from proofmesh import cli
    from proofmesh.host_drain import MAINTENANCE_HTML, MAINTENANCE_MESSAGE
    from test_mcp_and_merger import rpc
    from test_v02_ops import team_server

    db_path = tmp_path / "board.db"
    with closing(ProofMeshDB(db_path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        with team_server(service) as base:
            assert cli.main(["maintenance", "status", "--db", str(db_path)]) == 0
            assert "Maintenance off" in capsys.readouterr().out

            assert cli.main(["maintenance", "on", "--db", str(db_path)]) == 0
            assert "Maintenance on" in capsys.readouterr().out

            # 1) 浏览器 HTML 访问返回极简静态维护页（无外链脚本/样式，单次体积 < 1KB）
            for path in ("/", "/live", "/join", "/admin"):
                with pytest.raises(HTTPError) as exc:
                    urlopen(Request(base + path, headers={"Accept": "text/html,application/xhtml+xml"}))
                assert exc.value.code == 503
                assert exc.value.headers.get_content_type() == "text/html"
                body = exc.value.read().decode("utf-8")
                assert body == MAINTENANCE_HTML
                assert len(body.encode("utf-8")) < 1024
                assert "<script" not in body.lower() and "停机维护" in body

            with pytest.raises(HTTPError) as exc:
                urlopen(Request(base + "/status", headers={"Accept": "application/json, text/html;q=0.5"}))
            assert exc.value.code == 503
            assert exc.value.headers.get_content_type() == "text/html"
            assert exc.value.read().decode("utf-8") == MAINTENANCE_HTML

            # 2) API / MCP / 非 HTML 客户端返回结构化 JSON 错误（即使 API 路径携带 Accept: text/html 也返回 JSON）
            for path, data, headers in (
                ("/api/health", None, {"Accept": "text/html"}),
                ("/api/cluster/live", None, {}),
                ("/mcp", json.dumps(rpc("ping")).encode(), {"Content-Type": "application/json", "Accept": "text/html"}),
                ("/", None, {"Accept": "application/json"}),
                ("/status", None, {"Accept": "application/json, text/html;q=0"}),
                ("/status", None, {"Accept": "application/json, text/html; q = 0"}),
                ("/status", None, {"Accept": "text/html;q=0, */*;q=1"}),
                ("/status", None, {"Accept": "application/x-text/html"}),
            ):
                with pytest.raises(HTTPError) as exc:
                    urlopen(Request(base + path, data=data, headers=headers))
                assert exc.value.code == 503
                assert exc.value.headers.get_content_type() == "application/json"
                payload = json.loads(exc.value.read().decode("utf-8"))
                assert payload == {"error": MAINTENANCE_ERROR, "message": MAINTENANCE_MESSAGE}

            # 3) 关闭维护模式后立即恢复正常访问
            assert cli.main(["maintenance", "off", "--db", str(db_path)]) == 0
            assert "Maintenance off" in capsys.readouterr().out
            with urlopen(Request(base + "/api/health")) as res:
                assert res.status == 200
