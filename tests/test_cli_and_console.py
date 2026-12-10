"""Operator commands, task-scoped telemetry and role-aware console contract."""

import json
import secrets
import stat
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager
from pathlib import Path
from types import SimpleNamespace
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from proofmesh import __version__, cli, toolchain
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
    assert report["ok"]
    assert report["expected"] == {"toolchain": toolchain.TOOLCHAIN, "source": "default"}
    item = report["checks"]["lean_toolchain"]
    assert item["ok"] and item["expected"] == toolchain.TOOLCHAIN and item["source"] == "default"
    assert item["actual"] == toolchain.VERSION
    version = "4.36.01"
    assert cli.main(args) == 1
    changed = json.loads(capsys.readouterr().out)["checks"]["lean_toolchain"]
    assert not changed["ok"] and changed["actual"] == "4.36.01"


def test_doctor_default_output_is_short_and_verbose_expands(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(cli.shutil, "which", lambda *args, **kwargs: None)
    monkeypatch.setenv("PROOFMESH_LEAN_PROJECT", str(tmp_path))
    assert cli.main(["doctor", "--no-auto-discover"]) == 0
    default = capsys.readouterr().out.strip().splitlines()
    assert len(default) <= cli.DOCTOR_DEFAULT_LINES
    assert cli.main(["doctor", "--no-auto-discover", "--verbose"]) == 0
    verbose = capsys.readouterr().out.strip().splitlines()
    assert len(verbose) > len(default)


def test_doctor_default_output_lists_failures_within_the_budget(tmp_path, monkeypatch, capsys):
    monkeypatch.setattr(cli.shutil, "which", lambda *args, **kwargs: None)
    assert cli.main(["doctor", "--no-auto-discover", "--lean-project", str(tmp_path),
                     "--goldbach-repo", str(tmp_path), "--toolkit-dir", str(tmp_path)]) == 1
    lines = capsys.readouterr().out.strip().splitlines()
    assert len(lines) <= cli.DOCTOR_DEFAULT_LINES
    assert any(line.startswith("FAIL") for line in lines)
    assert any("另有" in line for line in lines)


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
        svc.claim_node("second", "b", model_id="gpt-5.4")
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


def test_snapshot_etags(blackboard, monkeypatch):
    monkeypatch.setenv("PROOFMESH_PUBLIC_LIVE_CACHE_SECONDS", "0")
    with live(blackboard) as (base, tokens):
        def get(path, token=None, condition=None):
            headers = {"Authorization": f"Bearer {token}"} if token else {}
            if condition is not None:
                headers["If-None-Match"] = condition
            try:
                response = urlopen(Request(base + path, headers=headers), timeout=5)
            except HTTPError as exc:
                response = exc
            with response:
                return response.status, response.headers, response.read()

        def enqueue(job_id):
            with blackboard.db.transaction() as conn:
                conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                                VALUES (?,'L1','mock','',0)""", (job_id,))

        enqueue("first-job")
        cluster = "/api/cluster/live"
        verifiers = "/api/verifiers"
        planner = tokens["planner"]
        assert get(verifiers, planner)[0] == 200  # Establish presence before comparing snapshots.
        snapshots = {}
        for path, token in ((cluster, None), (cluster, planner), (verifiers, planner)):
            status, headers, body = get(path, token)
            assert status == 200
            assert json.loads(body)
            etag = headers["ETag"]
            assert etag.startswith('W/"') and etag.endswith('"')
            strong = etag[2:]
            assert headers["Cache-Control"] == "private, no-cache"
            assert headers["Vary"] == "Authorization"
            for condition in (etag, strong, f'"other", {etag}', f'W/"other", {strong}', "*"):
                status, cached_headers, body = get(path, token, condition)
                assert status == 304
                assert body == b""
                assert cached_headers.get("Content-Length") is None
                for name in ("ETag", "Cache-Control", "Vary", "X-Content-Type-Options",
                             "X-Frame-Options", "Referrer-Policy"):
                    assert cached_headers[name] == headers[name]
            assert get(path, token, '"other,*,tag"')[0] == 200
            snapshots[path, token] = etag

        assert get(cluster, condition=snapshots[cluster, planner])[0] == 200
        assert get(cluster, planner, snapshots[cluster, None])[0] == 200
        assert get(verifiers, condition="*")[0] == 401
        assert get("/api/health", planner)[1]["Cache-Control"] == "no-store"

        # Planner auxiliary polling (/api/health, /api/verifiers) flips planner_presence
        # last_action to view_blackboard without invalidating /api/cluster/live's ETag.
        status, _, body = get(cluster, planner, snapshots[cluster, planner])
        assert status == 304 and body == b""

        # Idle worker heartbeats keep the /api/verifiers ETag stable until ONLINE/STALE flips.
        now = time.time()
        with blackboard.db.transaction() as conn:
            conn.execute("""INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at,trusted)
                            VALUES ('idle-worker','member-1','mock',?,1)""", (now - 10,))
        status, headers, body = get(verifiers, planner, snapshots[verifiers, planner])
        assert status == 200
        worker_etag = headers["ETag"]
        assert json.loads(body)["workers"][0]["status"] == "ONLINE"
        with blackboard.db.transaction() as conn:
            conn.execute("UPDATE verifier_workers SET last_heartbeat_at=? WHERE worker_id='idle-worker'", (now,))
        status, cached_headers, body = get(verifiers, planner, worker_etag)
        assert status == 304 and body == b"" and cached_headers.get("Content-Length") is None
        with blackboard.db.transaction() as conn:
            conn.execute("UPDATE verifier_workers SET last_heartbeat_at=? WHERE worker_id='idle-worker'", (now - 300,))
        status, headers, body = get(verifiers, planner, worker_etag)
        assert status == 200 and headers["ETag"] != worker_etag
        assert json.loads(body)["workers"][0]["status"] == "STALE"
        snapshots[verifiers, planner] = headers["ETag"]

        enqueue("second-job")
        for (path, token), etag in snapshots.items():
            status, headers, body = get(path, token, etag)
            assert status == 200 and headers["ETag"] != etag and body


def test_status_export_and_credits(tmp_path, blackboard, capsys, monkeypatch):
    source = ["--db", str(tmp_path / "board.db")]
    assert cli.main(["status", *source, "--json"]) == 0
    assert [t["task_id"] for t in json.loads(capsys.readouterr().out)] == ["first", "other"]
    assert cli.main(["status", "missing", *source]) == 1
    blackboard.claim_node("fact", "alice", model_id="gpt-5.4")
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
    export = ["export-merged", "first", *source]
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
               "--l1-sandbox", "none", "--sandbox-external"]
    assert cli.main(checked) == 1 and path.read_text() == "previous"
    ok = True
    assert cli.main(checked) == 0 and path.read_text() == proof
    assert cli.main(["credits", "first", *source, "--json"]) == 0
    payload = json.loads(capsys.readouterr().out)
    assert "alice" in payload["attribution_markdown"]
    assert cli.main(["credits", "first", *source]) == 0
    assert capsys.readouterr().out.rstrip() == payload["attribution_markdown"]


@pytest.mark.parametrize("command", ["status", "dispatch-queue"])
def test_cli_ready_only_reaches_catalogue_and_queue(tmp_path, blackboard, capsys, monkeypatch, command):
    observed = {}
    source_args = ["--db", str(tmp_path / "board.db")]
    if command == "status":
        def list_tasks(self, *, ready_only=False, managed_only=False):
            observed["ready_only"] = ready_only
            return []

        monkeypatch.setattr(ProofMeshService, "list_tasks", list_tasks)
    else:
        def get_dispatch_queue(self, *, model_id="unknown", limit=50, ready_only=False):
            observed["ready_only"] = ready_only
            return {"backend": "mock", "paused_count": 0, "queue": []}

        monkeypatch.setattr(ProofMeshService, "get_dispatch_queue", get_dispatch_queue)

    assert cli.main([command, *source_args, "--ready-only", "--json"]) == 0
    capsys.readouterr()
    assert observed["ready_only"] is True


def test_cli_status_ready_only_rejects_single_task_id(tmp_path, capsys):
    assert cli.main(["status", "demo-task", "--db", str(tmp_path / "unused.db"), "--ready-only", "--json"]) == 1
    assert "--ready-only applies only to the task catalogue" in capsys.readouterr().err


@pytest.mark.parametrize("command", [["status"], ["dispatch-queue", "--model-id", "gpt-5.4"]])
def test_cli_readiness_uses_local_or_host_signature_index(tmp_path, capsys, monkeypatch, command):
    index = tmp_path / "signatures.json"
    index.write_text(json.dumps({"revision": "demo", "modules": {"Demo.Extension": []}}), encoding="utf-8")
    board = tmp_path / "board.db"
    missing = tmp_path / "missing.json"
    env_name = "PROOFMESH_IMPORT_SIGNATURE_INDEX"
    monkeypatch.delenv(env_name, raising=False)
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    args = [*command, "--ready-only", "--json"]
    local = [*args, "--db", str(board)]

    def ready_tasks(argv):
        assert cli.main(argv) == 0
        payload = json.loads(capsys.readouterr().out)
        return {item["task_id"] for item in (payload["queue"] if isinstance(payload, dict) else payload)}

    with closing(ProofMeshDB(board)) as db:
        service = ProofMeshService(db, Verifier("mock"), import_signature_index=index)
        service.create_task("Conjectures.Demo.WithExtension", "True", task_id="indexed",
                            imports=["Demo.Extension"])
        service.create_task("Conjectures.Demo.Standalone", "True", task_id="standalone")
        assert ready_tasks(local) == {"standalone"}
        monkeypatch.setenv(env_name, str(index))
        assert ready_tasks(local) == {"indexed", "standalone"}

        monkeypatch.setenv(env_name, str(missing))
        assert cli.main(local) == 1
        assert missing.name in capsys.readouterr().err
        assert ready_tasks([*local, "--import-signature-index", str(index)]) == {"indexed", "standalone"}

        with live(service) as (base, tokens):
            path = "/api/tasks?ready_only=true" if command == ["status"] else "/api/dispatch/queue?model_id=gpt-5.4&ready_only=true"
            request = Request(base + path, headers={"Authorization": "Bearer " + tokens["prover"]})
            with urlopen(request, timeout=5) as response:
                payload = json.load(response)
            rows = payload["queue"] if isinstance(payload, dict) else payload
            assert {row["task_id"] for row in rows} == {"indexed", "standalone"}


def test_health_roles_and_recent_task_scoped_runs(blackboard):
    blackboard.claim_node("fact", "alice", model_id="gpt-5.4")
    for _ in range(30):
        blackboard.verify_draft("fact", "alice", "by fail")
    blackboard.submit_proof("fact", "alice", "by trivial")
    with live(blackboard) as (base, tokens):
        def get(path, token):
            with urlopen(Request(base + path, headers={"Authorization": "Bearer " + token}), timeout=5) as r:
                return json.load(r)
        for role in tokens:
            assert get("/api/health", tokens[role]) == {"ok": True, "api_mode": "headless", "backend": "mock",
                                                        "database_backend": "postgresql", "verifier_mode": "local",
                                                        "metacognition": False, "l1_sandbox": "none", "unsafe_host_l1": False,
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


def test_deploy_templates_are_hardened():
    root = Path(__file__).resolve().parent.parent
    dockerfile = (root / "deploy/Dockerfile.verifier").read_text(encoding="utf-8")
    assert "ARG LEAN_SHA256" in dockerfile and "sha256sum -c" in dockerfile
    ignore = (root / ".dockerignore").read_text(encoding="utf-8")
    for pattern in (".git", "*.sqlite3", ".venv", "__pycache__", ".pytest_cache",
                    "*.token", "members.json", "verifier.json"):
        assert pattern in ignore
    def unit(name):
        return (root / "deploy" / name).read_text(encoding="utf-8")
    coordinator, worker = unit("proofmesh.service.example"), unit("proofmesh-verifier-worker.service.example")
    sandboxed = [line.split("=")[0] for line in worker.splitlines()
                 if line.startswith(("Protect", "RestrictAddressFamilies", "CapabilityBoundingSet"))]
    assert sandboxed and all(key in coordinator for key in sandboxed)
    assert "ReadWritePaths=/var/lib/proofmesh" in coordinator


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
    from pg_test_helpers import _schema_exists, pg_subprocess_env
    dsn, env = pg_subprocess_env(tmp_path / "missing", create=False)
    cmd = [sys.executable, "-m", "proofmesh.cli", "credits", "absent", "--db", dsn]
    run = subprocess.run(cmd, text=True, capture_output=True, env=env)
    assert run.returncode == 1 and "does not exist" in run.stderr and not _schema_exists(dsn, env["PROOFMESH_DB_SCHEMA"])


def test_verifier_check_uses_the_l1_sandbox_unless_explicitly_external(tmp_path, monkeypatch, capsys):
    """P2-3: the check must not silently compile as a host process.

    The image is the deployment environment now, so the check has no container; but
    it keeps the L1 sandbox by default and only runs Lean on the host when the
    operator passes ``--sandbox-external``.
    """
    source = tmp_path / "Check.lean"
    source.write_text("theorem t : True := by trivial\n", encoding="utf-8")
    captured = {}

    class FakeVerifier:
        def __init__(self, backend=None, **kwargs):
            captured.update(backend=backend, **kwargs)

        def verify(self, *args, **kwargs):
            captured["verified"] = True
            return SimpleNamespace(ok=True, compiler_checked=True, diagnostic="")

    monkeypatch.setattr(cli, "Verifier", FakeVerifier)
    image = "ghcr.io/example/verifier@sha256:" + "a" * 64
    base = dict(source=source, image=image, draft=True, signature=None, target_module=None, allow_import=[])

    # Default: same sandbox policy as a Worker compile, no explicit opt-out.
    assert cli.verifier_check(SimpleNamespace(**base, sandbox_external=False)) == 0
    assert captured["backend"] == "lean"
    assert "l1_image" not in captured
    assert captured["unsafe_host_l1"] is False and captured["require_l1_sandbox"] is True
    assert captured["verified"] is True
    err = capsys.readouterr().err
    assert "--image is inert metadata" in err and "--sandbox-external" not in err

    # In-place host compile is an explicit, announced choice.
    captured.clear()
    assert cli.verifier_check(SimpleNamespace(**{**base, "image": None}, sandbox_external=True)) == 0
    assert captured["unsafe_host_l1"] is True and captured["require_l1_sandbox"] is False
    err = capsys.readouterr().err
    assert "--sandbox-external" in err and "host process" in err
    assert "inert metadata" not in err


def test_verifier_check_help_documents_the_in_place_risk(capsys):
    with pytest.raises(SystemExit) as exc:
        cli.main(["verifier-check", "--help"])
    assert exc.value.code == 0
    help_text = capsys.readouterr().out
    assert "--sandbox-external" in help_text
    assert "host process" in help_text and "in place" in help_text


def test_verifier_check_fails_loudly_without_a_sandbox(tmp_path, monkeypatch, capsys):
    """No bwrap/scope is a refusal with the escape hatch named, never a silent host compile."""
    source = tmp_path / "Check.lean"
    source.write_text("theorem t : True := by trivial\n", encoding="utf-8")

    class NoSandbox:
        def __init__(self, *args, **kwargs):
            raise ValueError("L1 bwrap requires systemd-run --user --scope with memory, PID and CPU limits")

    monkeypatch.setattr(cli, "Verifier", NoSandbox)
    assert cli.main(["verifier-check", str(source), "--draft"]) == 1
    err = capsys.readouterr().err
    assert "systemd-run" in err and "--sandbox-external" in err

    class NoBwrap:
        def __init__(self, *args, **kwargs):
            raise ValueError("unsandboxed L1 requires --sandbox-external")

    monkeypatch.setattr(cli, "Verifier", NoBwrap)
    assert cli.main(["verifier-check", str(source), "--draft"]) == 1
    err = capsys.readouterr().err
    # The message that already names the flag is not padded with a duplicate hint.
    assert err.count("--sandbox-external") == 1
