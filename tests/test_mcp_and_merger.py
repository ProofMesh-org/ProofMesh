import json
import os
import sqlite3
import subprocess
import sys
import threading
from contextlib import closing, contextmanager
from importlib.resources import files
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from examples.run_demo import run_flow
from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE, TASK, seed_demo
from proofmesh.guard import check_lean_source
from proofmesh.merger import merge_task, obligation
from proofmesh.rpc import ADMIN_TOOLS, PLANNER_TOOLS, PROVER_TOOLS, tools_for_role
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, build_l2_command


# Expected discovery with exploration and agent approval disabled.
DEFAULT_PLANNER_TOOLS = set(PROVER_TOOLS) | (set(PLANNER_TOOLS) - {"review_replan_proposal"})
DEFAULT_ROLE_TOOLS = {
    "prover": set(PROVER_TOOLS),
    "planner": DEFAULT_PLANNER_TOOLS,
    "admin": DEFAULT_PLANNER_TOOLS | set(ADMIN_TOOLS),
}


def assert_tool_catalog(tools, expected):
    assert sorted(tool["name"] for tool in tools) == sorted(expected)
    for tool in tools:
        schema = tool["inputSchema"]
        assert schema["type"] == "object" and schema["additionalProperties"] is False, tool["name"]
        assert isinstance(schema["properties"], dict) and isinstance(schema["required"], list), tool["name"]
        assert set(schema["required"]) <= schema["properties"].keys(), tool["name"]


def test_default_tool_catalog_contracts_are_exact_role_sets():
    for role, expected in DEFAULT_ROLE_TOOLS.items():
        assert set(tools_for_role(role)) == expected
        enabled = expected | ({"review_replan_proposal"} if role != "prover" else set())
        assert set(tools_for_role(role, allow_agent_approve_replan=True)) == enabled

    planner = set(tools_for_role("planner"))
    assert {"reflect_route", "review_count_counterexample", "get_task_summary",
            "set_node_dispatch", "run_red_team_audit"} <= planner


def assert_decomposition_guide(result):
    assert result["isError"] is False
    guide = json.loads(result["content"][0]["text"])
    assert guide["format"] == "markdown"
    assert guide["markdown"].startswith("# ProofMesh 拆题与复核指南")
    assert guide["markdown"] == files("proofmesh").joinpath("DECOMPOSITION_GUIDE.md").read_text(encoding="utf-8")


@contextmanager
def live(tmp_path, token=None, ttl=10):
    db = ProofMeshDB(tmp_path / "test.sqlite3", lease_ttl=ttl)
    try:
        service = ProofMeshService(db, Verifier("mock"))
        seed_demo(service)
        with ProofMeshHTTPServer(("127.0.0.1", 0), service, token) as server:
            worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            worker.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}", service
            finally:
                server.shutdown()
                worker.join()
    finally:
        db.close()


def rpc(method, params=None, id=1):
    msg = {"jsonrpc": "2.0", "method": method, "params": params or {}}
    if id is not None:
        msg["id"] = id
    return msg


def http(base, path, data=None, token=None, origin=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    if origin:
        headers["Origin"] = origin
    req = Request(base + path, data=None if data is None else json.dumps(data).encode(), headers=headers)
    with urlopen(req, timeout=5) as res:
        return res.status, res.read()


def test_http_mcp_and_rest(tmp_path):
    token = os.urandom(16).hex()
    with live(tmp_path, token) as (base, _):
        for path, body in (("/mcp", rpc("ping")), ("/api/tasks/" + TASK, None)):
            with pytest.raises(HTTPError) as exc:
                http(base, path, body)
            assert exc.value.code == 401
        with pytest.raises(HTTPError) as exc:
            http(base, "/mcp", rpc("ping"), token, origin="https://unrelated.invalid")
        assert exc.value.code == 403
        def call(method, params=None):
            return json.loads(http(base, "/mcp", rpc(method, params), token)[1])
        initialized = call("initialize", {"protocolVersion": "2025-06-18"})["result"]
        assert initialized["protocolVersion"] == "2025-06-18"
        assert "get_decomposition_guide" in initialized["instructions"]
        assert http(base, "/mcp", rpc("notifications/initialized", id=None), token) == (202, b"")
        assert call("ping")["result"] == {}
        tools = call("tools/list")["result"]["tools"]
        assert_tool_catalog(tools, DEFAULT_PLANNER_TOOLS)
        by_name = {tool["name"]: tool for tool in tools}
        for name in ("create_task", "replan_node", "submit_refinement", "submit_skeleton", "propose_replan"):
            assert "get_decomposition_guide" in by_name[name]["description"]
        assert by_name["get_decomposition_guide"]["inputSchema"]["properties"] == {}
        assert_decomposition_guide(call("tools/call", {"name": "get_decomposition_guide"})["result"])
        assert {"delegate_exploration", "claim_exploration"}.isdisjoint(t["name"] for t in tools)
        result = call("tools/call", {"name": "list_open_nodes", "arguments": {"task_id": TASK}})["result"]
        assert len(json.loads(result["content"][0]["text"])) == 2
        assert call("not_a_method")["error"]["code"] == -32601
        assert call("tools/call", {"name": "get_task_overview"})["error"]["code"] == -32602
        assert call("tools/call", {"name": "claim_node"})["error"]["code"] == -32602
        assert json.loads(http(base, "/api/health", token=token)[1])["ok"]
        data = {"module_name": MODULE, "frozen_statement": "True", "task_id": "task2"}
        assert http(base, "/api/tasks", data, token)[0] == 201
        assert len(json.loads(http(base, "/api/tasks", token=token)[1])) == 2


def test_full_http_churn_and_merge(tmp_path):
    with live(tmp_path, ttl=180) as (base, service):
        def expire_abandoned_claim(node_id, epoch):
            with service.db.transaction(write=False) as conn:
                expires_at, = conn.execute(
                    "SELECT lease_expires_at FROM nodes WHERE node_id=? AND lease_epoch=? AND status='LEASED'",
                    (node_id, epoch),
                ).fetchone()
            assert service.db.reclaim_expired_leases(now=expires_at) == 1

        merged = run_flow(base, expire_lease=expire_abandoned_claim)
        assert check_lean_source(merged["merged_source"]).ok
        nodes = service.get_task_overview(TASK)["nodes"]
        assert sorted(n["contributor"] for n in nodes if n["status"] == "VERIFIED") == ["codex", "codex", "cursor"]
        assert sum(n["status"] == "DECOMPOSED" for n in nodes) == 2


def test_stdio_mcp(tmp_path):
    token = os.urandom(16).hex()
    messages = [rpc("initialize"), rpc("notifications/initialized", id=None), rpc("tools/list", id=2),
                rpc("tools/call", {"name": "claim_node", "arguments": {"node_id": "sub_1", "agent_id": "stdio", "model_id": "gpt-5.4"}}, id=3),
                rpc("tools/call", {"name": "get_decomposition_guide"}, id=4)]
    with live(tmp_path, token) as (base, service):
        args = ["--db", str(tmp_path / "test.sqlite3"), "--verifier-backend", "mock"]
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", *args], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n", check=True, timeout=10)
        replies = [json.loads(line) for line in proc.stdout.splitlines()]
        assert [r["id"] for r in replies] == [1, 2, 3, 4]
        assert "get_decomposition_guide" in replies[0]["result"]["instructions"]
        assert_decomposition_guide(replies[3]["result"])
        tools = replies[1]["result"]["tools"]
        assert_tool_catalog(tools, DEFAULT_PLANNER_TOOLS)
        assert {"delegate_exploration", "claim_exploration"}.isdisjoint(t["name"] for t in tools)
        assert json.loads(replies[2]["result"]["content"][0]["text"])["node_id"] == "sub_1"
        service.force_release_node("sub_1")


def test_stdio_survives_a_database_error(tmp_path):
    path = tmp_path / "toy.sqlite"
    with closing(ProofMeshDB(path)) as db:
        ProofMeshService(db, Verifier("mock")).create_task(MODULE, "True", task_id="toy", root_node_id="root")

    def packet(i, method, params=None):
        return json.dumps(dict(jsonrpc="2.0", id=i, method=method, params=params or {})) + "\n"

    with subprocess.Popen([sys.executable, "-m", "proofmesh.mcp_stdio", "--db", str(path),
                           "--verifier-backend", "mock"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, text=True, encoding="utf-8") as proc:
        proc.stdin.write(packet(1, "initialize"))
        proc.stdin.flush()
        assert json.loads(proc.stdout.readline())["id"] == 1
        with closing(sqlite3.connect(path)) as conn:
            conn.execute("DROP TABLE member_presence")
            conn.commit()
        rest, stderr = proc.communicate(packet(2, "tools/call", {"name": "claim_node", "arguments": {
            "node_id": "root", "agent_id": "a"}}) + packet(3, "tools/list"), timeout=30)
        assert proc.returncode == 0, stderr
    replies = [json.loads(line) for line in rest.splitlines()]
    assert [r["id"] for r in replies] == [2, 3]
    assert replies[0]["error"] == {"code": -32603, "message": "Engine request failed"}
    assert "tools" in replies[1]["result"]


def test_smoke_client_refuses_redirects():
    from http.server import BaseHTTPRequestHandler, HTTPServer

    from proofmesh.smoke import Client

    hits = []

    class Redirect(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            # Drain the request body so closing the socket cannot reset the client.
            self.rfile.read(int(self.headers.get("Content-Length", 0)))
            hits.append(self.path)
            self.send_response(302)
            self.send_header("Location", "http://127.0.0.1:1/elsewhere")
            self.send_header("Content-Length", "0")
            self.end_headers()

    with HTTPServer(("127.0.0.1", 0), Redirect) as server:
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        try:
            with pytest.raises(HTTPError) as exc:
                Client(f"http://127.0.0.1:{server.server_port}", "probe", "gpt")
            assert exc.value.code == 302 and hits == ["/mcp"]
            exc.value.close()
        finally:
            server.shutdown()
            worker.join()


def test_import_gap_refuses_non_http_urls_and_failed_imports(tmp_path, monkeypatch, capsys):
    from proofmesh import import_gap

    lease = tmp_path / "lease.json"
    lease.write_text(json.dumps(dict(gap=dict(id="L-demo-toy", module=MODULE, statement="True", imports=[]),
                                     token="unused", path="unused")), encoding="utf-8")
    local = tmp_path / "local.txt"
    local.write_text("not a task", encoding="utf-8")

    class Response:
        def __init__(self, status):
            self.status = status

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    class Opener:
        def __init__(self, status):
            self.status = status

        def open(self, request, timeout):
            assert request.full_url == "https://example.invalid/api/tasks"
            return Response(self.status)

    with pytest.raises(ValueError, match="http"):
        import_gap.main([str(lease), "--url", local.as_uri()])
    assert capsys.readouterr().out == ""
    for status in (302, 500):
        monkeypatch.setattr(import_gap, "build_opener", lambda *args, code=status: Opener(code))
        with pytest.raises(ValueError, match=f"HTTP {status}"):
            import_gap.main([str(lease), "--url", "https://example.invalid/api/tasks"])
        assert capsys.readouterr().out == ""
    monkeypatch.setattr(import_gap, "build_opener", lambda *args: Opener(201))
    import_gap.main([str(lease), "--url", "https://example.invalid/api/tasks"])
    assert capsys.readouterr().out.strip() == "L-demo-toy"


def test_namespaces_hoist_imports_and_normalize():
    common = dict(statement="True", verified_body="by trivial", status="VERIFIED")
    nodes = [{**common, "node_id": "root", "parent_node_id": None, "status": "DECOMPOSED",
              "imports": ["Mathlib"], "glue_proof": "by exact aa"},
             {**common, "node_id": "aa", "parent_node_id": "root", "imports": ["Mathlib", "Lib.A"]},
             {**common, "node_id": "bb", "parent_node_id": "root", "imports": ["Lib.A"],
              "verified_body": "by\n  -- @[simp]\n  trivial"}]
    task = {"module_name": MODULE, "frozen_statement": "True"}
    assert not merge_task({**task, "frozen_statement": "False"}, nodes).ok
    result = merge_task(task, nodes)
    assert result.ok
    header, body = result.source.split("\n\n", 1)
    assert header == "import Lib.A\nimport Mathlib"
    assert "import" not in body and "@[local simp]" in body
    assert body.index("end ProofMesh.Node_bb") < body.index("theorem " + MODULE)
    assert not merge_task(task, [dict(nodes[0], parent_node_id="root")]).ok

    root = dict(node_id="root", statement="True", parent_node_id=None, imports=[], status="DECOMPOSED")
    a = dict(root, node_id="a", parent_node_id="root", depends_on=["b"])
    b = dict(a, node_id="b", depends_on=["a"])
    result = merge_task(task, [root, a, b])
    assert not result.ok and "cycle" in result.errors[0]
    with pytest.raises(ValueError, match="hypothesis name"):
        obligation("goal", "True", [], "by trivial", [a], deps=[a])


def test_real_backend_and_l2_command(monkeypatch, tmp_path):
    calls = []
    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        path = Path(cmd[-1]) if cmd[0] == "lake" else Path(next(s for s in cmd if s.startswith("type=bind")).split(",")[1][4:])
        assert "theorem goal : True" in path.read_text()
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, 128.5
    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    v = Verifier("lean", project_dir=tmp_path, l2_image="proofmesh-local", l1_sandbox="none", unsafe_host_l1=True)
    sig = "theorem goal : True"
    assert not v.verify(sig + " := by sorry", sig).ok and not calls
    assert v.verify(sig + " := by trivial", sig).compiler_checked
    assert v.preflight(sig + " := by trivial", sig).compiler_checked
    (local, local_args), (docker, docker_args) = calls
    assert local[:3] == ["lake", "env", "lean"] and "-DmaxHeartbeats=400000" in local
    assert v.verify(sig + " := by trivial", sig).peak_rss_mb == 128.5
    assert local_args["timeout"] == 180 and docker_args["timeout"] >= 900
    command = " ".join(docker)
    for option in ("--network none", "--read-only", "--pids-limit 128", "--cpus 6",
                   "--memory 12g --memory-swap 12g", "--ulimit fsize=268435456:268435456",
                   "--kill-after=10", "--cap-drop ALL"):
        assert option in command
    assert float(docker[docker.index("--kill-after=10") + 1]) == docker_args["timeout"] - 30
    assert build_l2_command(tmp_path / "proof.lean", "pinned")[0] == "docker"


def test_unavailable_preflight_preserves_merged_artifact(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    db = ProofMeshDB(tmp_path / "test.sqlite3")
    try:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(MODULE, "True", task_id="toy", root_node_id="root")
        svc.claim_node("root", "prover", model_id="gpt-5.4")
        svc.submit_proof("root", "prover", "by trivial")
        result = svc.run_preflight("toy")
        assert not result["ok"] and result["guard_ok"]
        assert "PROOFMESH_L2_IMAGE" in result["lean_error_digest"]
        assert result["execution_class"] == "ENV_FAULT" and result["retryable"]
        assert svc.get_merged_proof("toy")["status"] == "MERGED"
        assert db.conn.execute("SELECT COUNT(*) FROM verifications WHERE tier='L2'").fetchone()[0] == 1
    finally:
        db.close()


def test_demo_tolerates_slow_client_after_draft(monkeypatch):
    import time
    from proofmesh import smoke

    original = smoke.Client.call
    delayed = []

    def slow_client(self, tool, **kwargs):
        result = original(self, tool, **kwargs)
        if tool == "verify_draft" and not kwargs.get("expect_error") and not delayed:
            delayed.append(True)
            time.sleep(1.2)
        return result

    monkeypatch.setattr(smoke.Client, "call", slow_client)
    merged = smoke.run_smoke("mock", exercise_expiry=True)
    assert delayed and merged["status"] == "MERGED"
