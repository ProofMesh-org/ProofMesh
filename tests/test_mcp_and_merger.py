import json
import os
import subprocess
import sys
import threading
from contextlib import contextmanager
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from examples.run_demo import run_flow
from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE, TASK, seed_demo
from proofmesh.guard import check_lean_source
from proofmesh.merger import merge_task
from proofmesh.rpc import DESCRIPTIONS
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, build_l2_command


@contextmanager
def live(tmp_path, token=None, ttl=10):
    db = ProofMeshDB(tmp_path / "test.sqlite3", lease_ttl=ttl)
    try:
        service = ProofMeshService(db, Verifier("mock"))
        seed_demo(service)
        with ProofMeshHTTPServer(("127.0.0.1", 0), service, token) as server:
            worker = threading.Thread(target=server.serve_forever)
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
        assert b"ProofMesh" in http(base, "/")[1]
        for path, body in (("/mcp", rpc("ping")), ("/api/tasks/" + TASK, None)):
            with pytest.raises(HTTPError) as exc:
                http(base, path, body)
            assert exc.value.code == 401
        with pytest.raises(HTTPError) as exc:
            http(base, "/mcp", rpc("ping"), token, origin="https://unrelated.invalid")
        assert exc.value.code == 403
        def call(method, params=None):
            return json.loads(http(base, "/mcp", rpc(method, params), token)[1])
        assert call("initialize", {"protocolVersion": "2025-06-18"})["result"]["protocolVersion"] == "2025-06-18"
        assert http(base, "/mcp", rpc("notifications/initialized", id=None), token) == (202, b"")
        assert call("ping")["result"] == {}
        tools = call("tools/list")["result"]["tools"]
        assert {t["name"] for t in tools} == set(DESCRIPTIONS) - {"review_replan_proposal"}
        assert all(t["inputSchema"]["type"] == "object" for t in tools)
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
    with live(tmp_path, ttl=1) as (base, service):
        merged = run_flow(base)
        assert check_lean_source(merged["merged_source"]).ok
        nodes = service.get_task_overview(TASK)["nodes"]
        assert sorted(n["contributor"] for n in nodes if n["status"] == "VERIFIED") == ["codex", "codex", "cursor"]
        assert sum(n["status"] == "DECOMPOSED" for n in nodes) == 2


@pytest.mark.parametrize("mode", ["local", "remote"])
def test_stdio_mcp(tmp_path, mode):
    token = os.urandom(16).hex()
    messages = [rpc("initialize"), rpc("notifications/initialized", id=None), rpc("tools/list", id=2),
                rpc("tools/call", {"name": "claim_node", "arguments": {"node_id": "sub_1", "agent_id": "stdio"}}, id=3)]
    with live(tmp_path, token) as (base, _):
        args = ["--url", base + "/mcp", "--token", token] if mode == "remote" else [
            "--db", str(tmp_path / "test.sqlite3"), "--verifier-backend", "mock"]
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", *args], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n", check=True, timeout=10)
    replies = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [r["id"] for r in replies] == [1, 2, 3]
    assert {t["name"] for t in replies[1]["result"]["tools"]} == set(DESCRIPTIONS) - {"review_replan_proposal"}
    assert json.loads(replies[2]["result"]["content"][0]["text"])["node_id"] == "sub_1"


def test_stdio_reads_token_from_a_private_file(tmp_path, monkeypatch):
    token = os.urandom(16).hex()
    secret = tmp_path / "member-token"
    secret.write_text(token + "\n", encoding="utf-8")
    os.chmod(secret, 0o600)
    monkeypatch.delenv("PROOFMESH_TOKEN", raising=False)
    messages = [rpc("initialize"), rpc("tools/list", id=2)]
    with live(tmp_path, token) as (base, _):
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                               "--token-file", str(secret)], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n",
                              check=True, timeout=10)
    replies = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [r["id"] for r in replies] == [1, 2]
    missing = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                              "--token-file", str(tmp_path / "absent")],
                             text=True, encoding="utf-8", capture_output=True, input="")
    assert missing.returncode != 0 and "token file" in missing.stderr


def test_stdio_honours_a_custom_token_variable(tmp_path, monkeypatch):
    token = os.urandom(16).hex()
    monkeypatch.delenv("PROOFMESH_TOKEN", raising=False)
    monkeypatch.setenv("MESH_TOKEN", token)
    messages = [rpc("initialize"), rpc("tools/list", id=2)]
    with live(tmp_path, token) as (base, _):
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                               "--token-env", "MESH_TOKEN"], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n",
                              check=True, timeout=10)
    replies = [json.loads(line) for line in proc.stdout.splitlines()]
    assert [r["id"] for r in replies] == [1, 2]
    assert not [r for r in replies if "error" in r]
    # A missing variable must fail closed instead of silently sending no token.
    monkeypatch.delenv("MESH_TOKEN")
    with live(tmp_path, token) as (base, _):
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                               "--token-env", "MESH_TOKEN"], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n",
                              check=True, timeout=10)
    replies = [json.loads(line) for line in proc.stdout.splitlines()]
    assert any("error" in r for r in replies)


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX permission bits only")
def test_stdio_rejects_a_group_readable_token_file(tmp_path, monkeypatch):
    token = os.urandom(16).hex()
    secret = tmp_path / "member-token"
    secret.write_text(token + "\n", encoding="utf-8")
    os.chmod(secret, 0o644)
    monkeypatch.delenv("PROOFMESH_TOKEN", raising=False)
    messages = [rpc("initialize")]
    with live(tmp_path, token) as (base, _):
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                               "--token-file", str(secret)], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n")
        assert proc.returncode != 0 and "chmod 600" in proc.stderr
        os.chmod(secret, 0o600)
        proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", base + "/mcp",
                               "--token-file", str(secret)], text=True, encoding="utf-8",
                              capture_output=True, input="\n".join(map(json.dumps, messages)) + "\n",
                              check=True)
    assert json.loads(proc.stdout.splitlines()[0])["id"] == 1


def test_stdio_rejects_an_invalid_token_variable():
    proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", "http://127.0.0.1:1/mcp",
                           "--token-env", "TO-KEN"], text=True, encoding="utf-8",
                          capture_output=True, input="")
    assert proc.returncode == 2 and "shell identifier" in proc.stderr
    proc = subprocess.run([sys.executable, "-m", "proofmesh.mcp_stdio", "--url", "http://127.0.0.1:1/mcp",
                           "--token-env", "令牌"], text=True, encoding="utf-8", capture_output=True, input="")
    assert proc.returncode == 2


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


def test_frozen_signature_and_strict_guard():
    verifier = Verifier("mock")
    sig = "theorem goal : True"
    assert verifier.verify(sig + " := by trivial", sig).ok
    for source in ("theorem goal : False := by trivial",
                   f"/- /- nested -/\n{sig} :=\n-/\ntheorem goal : False := by trivial",
                   f"-- {sig} :=\ntheorem goal : False := by trivial"):
        assert not verifier.verify(source, sig).ok
    assert not verifier.verify(sig + " := by sorry", sig).guard_ok
    assert verifier.verify(sig + " := by sorry", sig, allow_sorry=True).ok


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
                   "--kill-after=10 900", "--cap-drop ALL"):
        assert option in command
    assert build_l2_command(tmp_path / "proof.lean", "pinned")[0] == "docker"


def test_preflight_failure_preserves_merged_artifact(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    db = ProofMeshDB(tmp_path / "test.sqlite3")
    try:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(MODULE, "True", task_id="toy", root_node_id="root")
        svc.claim_node("root", "prover")
        svc.submit_proof("root", "prover", "by trivial")
        result = svc.run_preflight("toy")
        assert not result["ok"] and result["guard_ok"]
        assert "PROOFMESH_L2_IMAGE" in result["lean_error_digest"]
        assert svc.get_merged_proof("toy")["status"] == "PREFLIGHT_FAILED"
        assert db.conn.execute("SELECT COUNT(*) FROM verifications WHERE tier='L2'").fetchone()[0] == 1
    finally:
        db.close()
