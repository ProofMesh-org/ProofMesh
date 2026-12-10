"""Release discovery, trusted installation, and draining across client transports."""

import hashlib
import json
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace
from urllib.request import Request, urlopen

import pytest

from suite_helpers import case_context

from proofmesh import __version__, cli, server, updater, worker
from proofmesh.worker_version import WORKER_VERSION
from proofmesh.rpc import tools_fingerprint
from proofmesh.verifier import VerifyResult
from proofmesh.verifier_pool import RemoteVerifier
from test_mcp_and_merger import http, rpc
from test_v02_ops import svc, team_server
from test_v20a_multi_planner_dispatch import roster


def test_version_and_source(tmp_path):
    assert updater.parse_semver("v2.7.0") == (2, 7, 0)
    assert updater.normalize_version("v2.7.0") == "2.7.0"
    assert updater.is_newer_version("2.7.0", "v2.10.0")
    for target in ("unknown", " 2.7.0", "2.7.0\n", "2.07.0", "2.7", "2.7.0+x", "2.7.0;echo", None, 2):
        assert updater.parse_semver(target) is None
        assert not updater.is_newer_version("2.7.0", target)
        with pytest.raises(ValueError):
            updater.build_upgrade_spec(target)
    assert not updater.is_newer_version("2.7.0", "v2.7.0")
    assert not updater.is_newer_version("unknown", "2.7.0")
    assert updater.build_upgrade_spec("v2.7.0") == "git+https://github.com/zhu-chen/ProofMesh.git@v2.7.0"
    for source in ("git+https://example.org/team/pm/", "https://example.org/team/pm"):
        assert updater.build_upgrade_spec("2.7.0", source) == "git+https://example.org/team/pm@v2.7.0"
    assert updater.build_upgrade_spec(None, tmp_path) == str(tmp_path.resolve())
    with pytest.raises(ValueError):
        updater.build_upgrade_spec("bad", tmp_path)

    for source in [
        "http://example.org/pm", "file:///tmp/project", "ssh://git@example.org/pm", "--index-url",
        "https://user:pass@example.org/pm", "git+https://example.org/repo@main",
        "https:///repo", "https://example.org:bad/repo", "https://example.org/a b",
        "https://example.org/repo;ls", "https://example.org/$(echo)", "https://example.org/back`tick",
        "https://example.org/repo#subdirectory=other", "https://example.org/repo%40main",
    ]:
        with case_context(source=source):
            with pytest.raises(ValueError):
                updater.build_upgrade_spec("1.0.0", source)
            with pytest.raises(ValueError):
                worker.VerifierWorker("http://localhost", update_source=source)


def test_upgrade_subprocesses():
    for pip_status, check_status, version, ok in [
        (0, 0, "2.7.0", True), (1, 0, "", False), (0, 1, "", False), (0, 0, "2.6.0", False),
    ]:
        with case_context(pip_status=pip_status, check_status=check_status, version=version):
            calls = []

            def runner(cmd, **options):
                calls.append(cmd)
                assert not options.get("capture_output") and not options["check"]
                assert options["stdout"] not in (None, subprocess.PIPE) and options["stderr"] not in (None, subprocess.PIPE)
                assert not options.get("shell")
                if len(calls) == 1:
                    options["stderr"].write(b"pip unavailable")
                    return subprocess.CompletedProcess(cmd, pip_status)
                assert Path(options["cwd"]).is_dir() and not list(Path(options["cwd"]).iterdir())
                assert "PYTHONPATH" not in options["env"]
                options["stdout"].write((version + "\n").encode("utf-8"))
                options["stderr"].write(b"import failed")
                return subprocess.CompletedProcess(cmd, check_status)

            result = updater.perform_upgrade("v2.7.0", python_executable="py", runner=runner)
            assert result["ok"] is ok and result["previous_version"] == __version__ and result["target_version"] == "2.7.0"
            assert calls[0] == ["py", "-m", "pip", "install", "--quiet", "--upgrade", updater.build_upgrade_spec("2.7.0")]
            if pip_status:
                assert len(calls) == 1 and result["error"] == "pip unavailable"
            else:
                assert calls[1:] == [["py", "-c", "import proofmesh; print(proofmesh.__version__)"]]
                if check_status:
                    assert result["error"] == "import failed"
                else:
                    assert result["installed_version"] == version
                    assert bool(result["error"]) != ok


def test_role_fingerprints_and_heartbeat(svc):
    keys, tokens = roster(lead="planner", peer="prover", gpu="verifier")
    svc.verifier = RemoteVerifier(svc.db, "mock")
    with team_server(svc, tokens) as base:
        for member, role in (("lead", "planner"), ("peer", "prover")):
            health = json.loads(http(base, "/api/health", token=keys[member])[1])
            listed = json.loads(http(base, "/mcp", rpc("tools/list"), keys[member])[1])["result"]["tools"]
            canonical = json.dumps(sorted(listed, key=lambda tool: tool["name"]),
                                   separators=(",", ":"), sort_keys=True, ensure_ascii=False)
            digest = hashlib.sha256(canonical.encode()).hexdigest()[:16]
            assert health["version"] == __version__ and health["tools_fingerprint"] == digest == tools_fingerprint(role)
            for message, status in [(rpc("initialize"), 200), (rpc("notifications/initialized", id=None), 202)]:
                headers = {"Authorization": "Bearer " + keys[member], "Content-Type": "application/json"}
                req = Request(base + "/mcp", json.dumps(message).encode(), headers=headers)
                with urlopen(req) as response:
                    assert response.status == status
                    assert response.headers["X-ProofMesh-Version"] == __version__
                    assert response.headers["X-ProofMesh-Tools-Hash"] == digest
                    if status == 200:
                        assert json.load(response)["result"]["capabilities"]["tools"]["listChanged"] is True
        assert tools_fingerprint() != tools_fingerprint("prover")
        msg = dict(worker_id="worker-1", worker_version="2.6.0", backend="mock")
        ack = json.loads(http(base, "/api/verifiers/heartbeat", msg, keys["gpu"])[1])
        assert ack["host_version"] == __version__ and ack["update_available"] and ack["target_tag"] == "v" + __version__
        snap = json.loads(http(base, "/api/cluster/live", token=keys["peer"])[1])
        assert snap["runtime"]["version"] == __version__
        entry = snap["leaderboards"]["verifiers"][0]
        assert entry["worker_version"] == "2.6.0" and entry["update_available"]
        alert, = [a for a in snap["alerts"] if a["code"] == "WORKER_OUTDATED"]
        assert alert["severity"] == "info" and "worker-1" in alert["message"]
    with pytest.raises(ValueError, match="worker_version"):
        svc.verifier.record_heartbeat("w", trusted=True, backend="mock", worker_version="界" * 14)

    pool = RemoteVerifier(svc.db)
    pool.record_heartbeat("legacy", trusted=True, backend="lean", worker_version="2.9.0")
    with pytest.raises(ValueError, match="v2.10.0"):
        pool.claim_job("legacy", trusted=True, backend="lean", kinds=["L1", "AXIOMS"])


@pytest.mark.parametrize("success", [True, False])
def test_worker_drains_claim_then_compile(success, tmp_path):
    claiming, release_claim, compiling, finish, completed, upgraded, restarted, resumed = [
        threading.Event() for _ in range(8)]
    attempts = []
    claims = []
    target = "9.0.0"

    def upgrade(version, *, source):
        attempts.append((version, source, w._active, completed.is_set()))
        upgraded.set()
        return {"ok": success, "error": "pip unavailable"}

    def restart():
        assert all(not thread.is_alive() for thread in w._threads if thread is not threading.current_thread())
        restarted.set()

    w = worker.VerifierWorker("http://localhost", auto_update=True, update_source=tmp_path, backend="mock",
                              poll_wait=0, heartbeat_interval=0.03, upgrader=upgrade, reexec=restart)

    def post(path, payload, timeout=None):
        if path == "heartbeat":
            assert payload["worker_version"] == WORKER_VERSION
            assert claiming.wait(3)
            return dict(host_version=target, update_available=True, source="https://untrusted.invalid/x")
        if path == "jobs/claim":
            claims.append(path)
            if len(claims) == 1:
                claiming.set()
                assert release_claim.wait(3)
                return {"job": dict(job_id="j", lease_ttl=60, lease_epoch=1)}
            resumed.set()
            return {"job": None}
        assert path == "jobs/j/complete"
        completed.set()
        return {}

    def execute(job):
        compiling.set()
        assert finish.wait(3)
        return VerifyResult.failure("mock", "diagnostic")

    w._post, w._execute = post, execute
    try:
        w.start()
        assert claiming.wait(3)
        deadline = time.monotonic() + 3
        while not w._pending_update and time.monotonic() < deadline:
            time.sleep(.005)
        assert w._pending_update == target and not w.run_once() and len(claims) == 1
        assert not upgraded.is_set()
        release_claim.set()
        assert compiling.wait(3) and not w.run_once() and not upgraded.is_set()
        finish.set()
        assert upgraded.wait(3)
        if success:
            assert restarted.wait(3) and w.stop_event.is_set() and len(claims) == 1
        else:
            assert resumed.wait(3) and not w.stop_event.is_set() and not restarted.is_set()
            assert w._update_cooldown_until > time.monotonic()
            w._heartbeat()
            assert w._pending_update is None
        assert attempts == [(target, tmp_path, 0, True)]
    finally:
        release_claim.set()
        finish.set()
        w.stop()


def test_cli_discovery_and_local_source(svc, monkeypatch, tmp_path, capsys):
    keys, tokens = roster(peer="prover")
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    monkeypatch.delenv("PROOFMESH_TOKEN", raising=False)
    monkeypatch.setattr(cli, "__version__", "2.6.0")
    with team_server(svc, tokens) as base:
        for auth in ([], ["--token", keys["peer"]]):
            assert cli.main(["upgrade", "--url", base, "--check", "--json", *auth]) == 0
            result = json.loads(capsys.readouterr().out)
            assert result["target_version"] == __version__ and result["update_available"]
    calls = []
    def install(cmd, **kwargs):
        calls.append(cmd)
        return subprocess.CompletedProcess(cmd, 0, "2.7.0.dev1", "")
    monkeypatch.setattr(updater.subprocess, "run", install)
    assert cli.main(["upgrade", "--source", str(tmp_path), "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["installed_version"] == "2.7.0.dev1"
    assert len(calls) == 2 and calls[0][-1] == str(tmp_path.resolve())
    assert cli.main(["upgrade"]) == 1
    assert "requires" in capsys.readouterr().err


@pytest.mark.parametrize("lease_released", [False, True])
def test_public_cache(svc, monkeypatch, lease_released):
    keys, tokens = roster(peer="prover")
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    monkeypatch.setenv("PROOFMESH_PUBLIC_LIVE_CACHE_SECONDS", "0.25")
    now = time.monotonic()
    monkeypatch.setattr(server, "time", SimpleNamespace(monotonic=lambda: now, time=time.time))
    calls = []
    get_cluster_live = svc.get_cluster_live

    def snapshot(*, host_started_at, public):
        calls.append(public)
        data = {"text": keys["peer"] if public else "private", "serial": len(calls)}
        if lease_released:
            data.update(get_cluster_live(host_started_at=host_started_at, public=public))
            data["online"]["provers"]["active_leased_nodes"] = 1
        return data
    monkeypatch.setattr(svc, "get_cluster_live", snapshot)
    with team_server(svc, tokens) as base:
        def read(token=None):
            return http(base, "/api/cluster/live", token=token)[1]
        first = read()
        assert b"[redacted]" in first
        assert b"private" in read(keys["peer"])
        assert first == read() and calls == [True, False]
        now += 0.26
        assert first != read() and calls == [True, False, True]


def test_restart_preserves_worker_arguments(monkeypatch, tmp_path):
    argv = ["--url", "http://localhost", "--auto-update", "--update-source", str(tmp_path), "--only-own"]
    for platform in ["nt", "posix"]:
        with monkeypatch.context() as patch:
            w = worker.VerifierWorker("http://localhost", argv=argv, backend="mock")
            calls = []
            env = dict(os.environ, PYTHONPATH="old-checkout")
            def execv(executable, command):
                calls.append((command, env))
                assert executable == sys.executable
            def popen(command, *, env):
                calls.append((command, env))
            patch.setattr(worker, "os", SimpleNamespace(name=platform, environ=env, execv=execv))
            patch.setattr(worker.subprocess, "Popen", popen)
            w._restart()
            (command, child_env), = calls
            assert command == [sys.executable, "-m", "proofmesh.cli", "verifier-worker", *argv]
            assert "PYTHONPATH" not in child_env and child_env["PYTHONSAFEPATH"] == "1"


def test_worker_cli_can_disable_configured_sandbox_external(tmp_path, monkeypatch):
    captured = {}

    class Stub:
        stop_event = threading.Event()

        def __init__(self, url, **kwargs):
            captured.update(kwargs)

        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return False

    Stub.stop_event.set()
    monkeypatch.setattr(worker, "VerifierWorker", Stub)
    path = tmp_path / "verifier.json"
    path.write_text(json.dumps({"url": "http://localhost", "backend": "mock", "sandbox_external": True}))
    if os.name != "nt":
        path.chmod(0o600)
    assert worker.main(["--config", str(path), "--no-auto-discover"]) == 0
    assert captured["sandbox_external"] is True
    assert worker.main(["--config", str(path), "--no-auto-discover", "--no-sandbox-external"]) == 0
    assert captured["sandbox_external"] is False


def test_upgrade_timeout_does_not_wait_for_descendant_handles(monkeypatch, tmp_path):
    """A descendant holding inherited stdout/stderr handles must not block timeout recovery."""
    monkeypatch.setattr(updater, "INSTALL_TIMEOUT", 1.0)
    monkeypatch.setattr(updater, "VERSION_CHECK_TIMEOUT", 1.0)

    for stage in ("install", "version"):
        with case_context(stage=stage):
            check_descendant_timeout(tmp_path, stage)


def check_descendant_timeout(tmp_path, blocked_stage):
    ready_file = tmp_path / f"{blocked_stage}.ready"
    done_file = tmp_path / f"{blocked_stage}.done"
    descendant_script = (
        "import os, pathlib, sys, time; "
        "sys.stdout.write('descendant-out\\n'); sys.stdout.flush(); "
        "sys.stderr.write('descendant-err\\n'); sys.stderr.flush(); "
        "pathlib.Path(sys.argv[1]).write_text(str(os.getpid()), encoding='utf-8'); "
        "time.sleep(5.0); "
        "pathlib.Path(sys.argv[2]).write_text('done', encoding='utf-8')"
    )
    child_script = (
        "import subprocess, sys, time; "
        "subprocess.Popen([sys.executable, '-c', sys.argv[1], sys.argv[2], sys.argv[3]]); "
        "time.sleep(5.0)"
    )
    calls = []

    def runner(command, **options):
        stage = "install" if not calls else "version"
        calls.append(stage)
        if stage == blocked_stage:
            # Preserve the exact production output-capture kwargs from perform_upgrade.
            return subprocess.run(
                [sys.executable, "-c", child_script, descendant_script, str(ready_file), str(done_file)],
                **options,
            )
        return subprocess.CompletedProcess(command, 0, "2.7.0\n", "")

    outcome = {}
    requests = []

    def run_flow():
        try:
            result = updater.perform_upgrade("2.7.0", runner=runner)
            outcome["result"] = result
            instance = worker.VerifierWorker("http://localhost", backend="mock", auto_update=True,
                                            upgrader=lambda *args, **kwargs: result)
            instance._pending_update = "9.0.0"
            instance._drain_and_upgrade()

            def post(path, *args, **kwargs):
                requests.append(path)
                return {"job": None}

            instance._post = post
            outcome["run_once"] = instance.run_once()
            outcome["pending"] = instance._pending_update
            outcome["stopped"] = instance.stop_event.is_set()
            outcome["cooldown_until"] = instance._update_cooldown_until
            outcome["descendant_done_at_resume"] = done_file.exists()
        except BaseException as exc:
            outcome["exc"] = exc

    started = time.monotonic()
    thread = threading.Thread(target=run_flow, daemon=True)
    thread.start()
    try:
        # Outer cap shorter than the descendant's 5s sleep; fails fast if timeout blocks on pipe EOF.
        thread.join(timeout=3.0)
        elapsed = time.monotonic() - started
        assert not thread.is_alive(), f"upgrade timeout hung past outer 3.0s cap ({blocked_stage})"
        assert "exc" not in outcome, repr(outcome.get("exc"))
        assert ready_file.exists(), "descendant process did not start before timeout"
        assert not outcome["descendant_done_at_resume"], "worker resumed only after descendant exited"
        assert elapsed < 4.5
        result = outcome["result"]
        assert not result["ok"] and "timed out" in result["error"]
        assert calls == (["install"] if blocked_stage == "install" else ["install", "version"])
        assert outcome["pending"] is None and not outcome["stopped"]
        assert outcome["cooldown_until"] > time.monotonic()
        assert outcome["run_once"] is False and requests == ["jobs/claim"]
    finally:
        if ready_file.exists():
            try:
                pid = int(ready_file.read_text(encoding="utf-8").strip())
                os.kill(pid, signal.SIGTERM)
            except (OSError, ValueError):
                pass
