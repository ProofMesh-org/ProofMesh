"""Operator commands, task-scoped telemetry and role-aware console contract."""

import json
import os
import secrets
import stat
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from html.parser import HTMLParser
from types import SimpleNamespace
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from proofmesh import __version__, cli
from proofmesh.dashboard import PAGE
from proofmesh.db import ProofMeshDB
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.rpc import tools_fingerprint
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def test_doctor_explicit_paths_and_optional_tools(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(cli.shutil, "which", lambda tool, **kwargs: None)
    monkeypatch.setenv("PROOFMESH_LEAN_PROJECT", str(tmp_path))
    assert cli.main(["doctor", "--no-auto-discover", "--json"]) == 0
    checks = json.loads(capsys.readouterr().out)["checks"]
    assert checks["python"]["ok"] and not checks["lake"]["ok"]
    for name in ("lean-project", "goldbach-repo", "toolkit-dir"):
        assert cli.main(["doctor", "--no-auto-discover", "--" + name, str(tmp_path)]) == 1
        assert "FAIL" in capsys.readouterr().out
    for name in ("tools/goldbach.py", ".github/scripts/outside-guard.mjs", "scripts/check_guards.py",
                 "lakefile.toml", ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"):
        p = tmp_path / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.touch()
    monkeypatch.setattr(cli.shutil, "which", lambda name, **kwargs: "/bin/" + name)
    version = "4.36.0"
    def run(cmd, *, cwd, **kwargs):
        assert cmd == ["/bin/lake", "env", "lean", "--version"]
        assert cwd == tmp_path
        return SimpleNamespace(stdout=f"Lean (version {version}, fixture)", returncode=0)
    monkeypatch.setattr(cli.subprocess, "run", run)
    args = ["doctor", "--no-auto-discover", "--json", "--lean-project", str(tmp_path), "--goldbach-repo", str(tmp_path),
            "--toolkit-dir", str(tmp_path)]
    assert cli.main(args) == 0
    report = json.loads(capsys.readouterr().out)
    assert report["ok"] and report["checks"]["pinned_4.36.0"]["ok"]
    version = "4.36.01"
    assert cli.main(args) == 1


def test_init_tokens_private_atomic_rotation(tmp_path, capsys):
    path = tmp_path / "members.json"
    for planner, provers in [
        ("", "a"), ("a:b", "p"), ("a", "a"), ("a", "p,p"), ("a", "p, "), ("a", ""), ("a", "b:c"),
    ]:
        assert cli.main(["init-tokens", "--planner", planner, "--provers", provers, "--out", str(path)]) == 1, (planner, provers)
        assert not path.exists()
    args = ["init-tokens", "--planner", "p", "--provers", "a,b", "--out", str(path)]
    assert cli.main(args) == 0
    tokens = json.loads(path.read_text())
    out = capsys.readouterr().out
    assert str(path) in out and "planner p" in out and all(k not in out for k in tokens)
    assert all(len(k) >= 43 for k in tokens)
    assert {i["member_id"]: i["role"] for i in tokens.values()} == {"p": "planner", "a": "prover", "b": "prover"}
    if sys.platform != "win32":
        # Windows has no POSIX permission bits: os.stat reports 0o666 whatever the
        # file was created with, so the 0600 tightening can only be asserted on POSIX.
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
    before = path.stat().st_ino
    assert cli.main(args) == 1
    assert json.loads(path.read_text()) == tokens
    capsys.readouterr()
    assert cli.main([*args, "--force", "--print-secrets"]) == 0
    rotated = json.loads(capsys.readouterr().out)
    assert rotated == json.loads(path.read_text()) and not (tokens.keys() & rotated.keys())
    assert path.stat().st_ino != before
    if sys.platform != "win32":
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert list(tmp_path.iterdir()) == [path]


def test_simultaneous_init_cannot_overwrite(tmp_path):
    path = tmp_path / "tokens"
    def write(member):
        return cli.main(["init-tokens", "--planner", member, "--out", str(path)])
    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(write, ["first", "second"]))
    assert sorted(results) == [0, 1]
    [entry] = json.loads(path.read_text()).values()
    assert entry["member_id"] == ["first", "second"][results.index(0)]


@pytest.fixture
def blackboard(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task("Conjectures.Demo.Status", "True", task_id="first", root_node_id="root",
                        allowed_imports=["ResearchSupport.GRH"],
                        child_specs=[{"node_id": "fact", "statement": "True"},
                                     {"node_id": "step", "statement": "True", "depends_on": ["fact"]}],
                        glue_proof="by exact step")
        svc.create_task("Conjectures.Demo.Other", "True", task_id="other", root_node_id="second")
        svc.claim_node("second", "b")
        svc.submit_proof("second", "b", "by trivial")
        yield svc


@contextmanager
def live(svc):
    roster = {role: "pm_" + secrets.token_urlsafe(32) for role in ("planner", "prover")}
    tokens = {k: dict(role=role, member_id=role + "-one") for role, k in roster.items()}
    with ProofMeshHTTPServer(("127.0.0.1", 0), svc, tokens=tokens) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", roster
        finally:
            server.shutdown()
            thread.join()


@pytest.mark.parametrize("mode", ["db", "url"])
def test_status_export_and_credits(tmp_path, blackboard, capsys, mode, monkeypatch):
    from contextlib import nullcontext

    with live(blackboard) if mode == "url" else nullcontext() as remote:
        if remote:
            base, tokens = remote
            source = ["--url", base, "--token", tokens["prover"]]
            assert cli.main(["status", "--url", base, "--token", ""]) == 1
            assert "401" in capsys.readouterr().err
        else:
            source = ["--db", str(tmp_path / "board.db")]
        assert cli.main(["status", *source, "--json"]) == 0
        assert [t["task_id"] for t in json.loads(capsys.readouterr().out)] == ["first", "other"]
        assert cli.main(["status", "missing", *source]) == 1
        blackboard.claim_node("fact", "alice")
        with blackboard.db.transaction() as conn:
            conn.execute("UPDATE nodes SET status='NEEDS_REPLAN' WHERE node_id='step'")
        assert cli.main(["status", "first", *source, "--json"]) == 0
        summary = json.loads(capsys.readouterr().out)
        assert summary["node_counts"]["LEASED"] == 1 and summary["needs_replan"] == ["step"]
        assert summary["status"] == "ACTIVE" and summary["depends_on"] == {"step": ["fact"]}
        [lease] = summary["active_leases"]
        assert lease["holder"] == "alice" and lease["node_id"] == "fact" and lease["remaining_seconds"] > 0
        assert cli.main(["status", "first", *source]) == 0
        out = capsys.readouterr().out
        assert "NEEDS_REPLAN step" in out and "step depends_on fact" in out
        path = tmp_path / "Proof.lean"
        path.write_text("previous")
        export_source = ["--url", base, "--token", tokens["planner"]] if remote else source
        if remote:
            assert cli.main(["export-merged", "first", *source, "--out", str(path)]) == 1
            assert "403" in capsys.readouterr().err
        export = ["export-merged", "first", *export_source]
        assert cli.main([*export, "--out", str(path)]) == 1 and path.read_text() == "previous"
        assert "no merged proof" in capsys.readouterr().err
        blackboard.submit_proof("fact", "alice", "by trivial")
        blackboard.replan_node("step", proof_body="by trivial")
        proof = blackboard.get_merged_proof("first")["merged_source"]
        assert cli.main(export) == 0 and capsys.readouterr().out == proof
        ok = False
        def audit(self, source, theorem, *, allowed_imports):
            assert self.backend == "lean" and self.project_dir == tmp_path
            assert theorem == "Conjectures.Demo.Status" and source == proof
            assert allowed_imports == ["ResearchSupport.GRH"]
            return SimpleNamespace(ok=ok, lean_error_digest="failed audit")
        monkeypatch.setattr(Verifier, "check_axioms", audit)
        checked = [*export, "--out", str(path), "--check-axioms", "--lean-project", str(tmp_path),
                   "--l1-sandbox", "none", "--unsafe-host-l1"]
        assert cli.main(checked) == 1 and path.read_text() == "previous"
        ok = True
        assert cli.main(checked) == 0 and path.read_text() == proof
        assert cli.main(["credits", "first", *source, "--json"]) == 0
        payload = json.loads(capsys.readouterr().out)
        assert "alice" in payload["attribution_markdown"]
        assert cli.main(["credits", "first", *source]) == 0
        assert capsys.readouterr().out.rstrip() == payload["attribution_markdown"]


def test_health_roles_and_recent_task_scoped_runs(blackboard):
    blackboard.claim_node("fact", "alice")
    for _ in range(30):
        blackboard.verify_draft("fact", "alice", "by fail")
    blackboard.submit_proof("fact", "alice", "by trivial")
    with live(blackboard) as (base, tokens):
        def get(path, token):
            with urlopen(Request(base + path, headers={"Authorization": "Bearer " + token}), timeout=5) as r:
                return json.load(r)
        for role in tokens:
            assert get("/api/health", tokens[role]) == {"ok": True, "backend": "mock", "verifier_mode": "local",
                                                        "l1_sandbox": "none", "unsafe_host_l1": False,
                                                        "role": role, "roles": [role], "member_id": role + "-one",
                                                        "version": __version__, "tools_fingerprint": tools_fingerprint(role)}
        runs = get("/api/tasks/first/verifications", tokens["prover"])
        assert len(runs) == 30 and all(r["node_id"] == "fact" for r in runs)
        assert runs == sorted(runs, key=lambda r: -r["run_id"])
        assert blackboard.list_verifications("first", 2) == runs[:2]
        assert set(runs[0]) == {"node_id", "run_id", "tier", "backend", "ok", "guard_ok", "duration_ms",
                                "peak_rss_mb", "verifiable_fact", "lean_error_digest"}
        assert runs[0]["ok"] and runs[0]["guard_ok"] and runs[0]["backend"] == "mock"
        assert not runs[1]["ok"] and runs[1]["lean_error_digest"]
        for path, token, code in [("missing", tokens["planner"], 404), ("first", "", 401)]:
            with pytest.raises(HTTPError) as exc:
                get("/api/tasks/" + path + "/verifications", token)
            assert exc.value.code == code


def test_dashboard_dom_integrity():
    class Ids(HTMLParser):
        def __init__(self):
            super().__init__()
            self.ids = []
        def handle_starttag(self, tag, attrs):
            if "id" in dict(attrs):
                self.ids.append(dict(attrs)["id"])
    parser = Ids()
    parser.feed(PAGE)
    assert len(parser.ids) == len(set(parser.ids))
    assert {"identity", "tasks", "counts", "progress", "nodes", "prelude", "runs", "cache",
            "copy-proof", "copy-credits", "download", "client-config", "client-config-section"} <= set(parser.ids)
    assert {"redeem-code", "redeem-member", "redeem-submit", "redeem-token", "redeem-result",
            "admin-invites-panel", "invite-role", "invite-member", "admin-command"} <= set(parser.ids)
    for sink in ("localStorage", "sessionStorage", "innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval("):
        assert sink not in PAGE
    for required in ("role === 'planner'", "n.status === 'LEASED'", "'/guidance'", "'/release'",
                     "'/verifications'", "navigator.clipboard.writeText", "URL.createObjectURL",
                     "document.createElement", "textContent", "tick", "n.depends_on"):
        assert required in PAGE

    prompt = PAGE.split("const lines = [", 1)[1].split("el('agent-prompt').textContent", 1)[0]
    assert all(cmd not in prompt for cmd in ("codex mcp add", "claude mcp add-json", "pip install"))
    for phrase in ("Planner 元认知层", "[meta]", "get_metacognition_report", "list_failure_history",
                   "预测覆盖率", "STATEMENT_FALSE", "replan_node 的 rationale"):
        assert phrase in prompt, phrase
    assert "--disallowedTools" in PAGE and "ProofMesh.git@v2.11.0" in PAGE


def test_smoke_test_real_http_and_failure(tmp_path, monkeypatch, capsys):
    assert cli.main(["smoke-test", "--backend", "mock"]) == 0
    out = capsys.readouterr().out.splitlines()
    assert len(out) == 1 and out[0].startswith("PASS mock ") and out[0].endswith("s")
    monkeypatch.setenv("PATH", str(tmp_path))
    assert cli.main(["smoke-test", "--backend", "lean", "--lean-project", str(tmp_path)]) == 1
    out = capsys.readouterr().out.splitlines()
    assert len(out) == 1 and out[0].startswith("FAIL lean ") and "lake" in out[0]


def test_forwarded_entry_points(tmp_path, capsys):
    for command, option in (("serve", "--lease-ttl"), ("import-gap", "--skeleton")):
        with pytest.raises(SystemExit) as exc:
            cli.main([command, "--help"])
        assert exc.value.code == 0 and option in capsys.readouterr().out
    lease = tmp_path / "fixture.json"
    lease.write_text(json.dumps({"gap": {"id": "fixture", "module": "Conjectures.Demo.Gap", "statement": "True"}}))
    args = ["--db", str(tmp_path / "import.db")]
    assert cli.main(["import-gap", str(lease), *args, "--verifier-backend", "mock"]) is None
    assert cli.main(["status", *args]) == 0 and "Conjectures.Demo.Gap" in capsys.readouterr().out
    cmd = [sys.executable, "-m", "proofmesh.cli", "credits", "absent", "--db", str(tmp_path / "missing")]
    run = subprocess.run(cmd, text=True, capture_output=True)
    assert run.returncode == 1 and "does not exist" in run.stderr and not os.path.exists(cmd[-1])
