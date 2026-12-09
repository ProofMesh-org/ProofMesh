"""A truncated HTTP reply must not terminate the line-delimited MCP proxy."""

from contextlib import closing
import io
import json
import sys
from types import SimpleNamespace
from urllib.error import HTTPError

import pytest

from proofmesh import mcp_stdio
from proofmesh.db import ProofMeshDB
from proofmesh.host_drain import MAINTENANCE_ERROR, maintenance_marker
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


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
    monkeypatch.setattr(mcp_stdio, "ProofMeshDB", lambda _path: pytest.fail("maintenance opened the database"))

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


def test_http_maintenance_returns_json(tmp_path, capsys):
    from urllib.request import Request, urlopen
    from proofmesh import cli
    from proofmesh.host_drain import MAINTENANCE_MESSAGE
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
