"""The Worker's one-shot Host compatibility probe (``--probe-host``).

``--once`` cannot prove that a Host answered the three control-plane calls: the
slot loop returns ``False`` before sending a claim whenever the compile slot is
busy, memory pressure pauses dispatch or a self-check is still pending, and the
CLI discards that value. These tests pin the replacement: every step must hit the
wire and a non-2xx answer must fail the probe.
"""

import io
import json
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from proofmesh import worker as worker_module
from proofmesh.worker import VerifierWorker

HEARTBEAT = "/api/verifiers/heartbeat"
ADMISSION = "/api/verifiers/admission"
CLAIM = "/api/verifiers/jobs/claim"

POLICY = {
    "baseline_id": "fixture-baseline",
    "session_seconds": 3600,
    "probes": {"project": ["Mathlib"]},
}


@contextmanager
def fake_host(routes):
    """Serve one fake Host; ``routes`` maps ``(method, path)`` to ``(status, payload)``."""
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def _respond(self, method):
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length) if length else b""
            path = self.path.split("?", 1)[0]
            seen.append({"method": method, "path": self.path, "body": body})
            status, payload = routes.get((method, path), (404, {"error": "route_not_taken_over"}))
            data = payload if isinstance(payload, (bytes, bytearray)) else json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            try:
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                pass

        def do_GET(self):
            self._respond("GET")

        def do_POST(self):
            self._respond("POST")

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", seen
        finally:
            server.shutdown()
            thread.join()


def make_worker(url, tmp_path, monkeypatch, **overrides):
    monkeypatch.delenv("PROOFMESH_LEAN_BIN", raising=False)
    monkeypatch.delenv("PROOFMESH_WORKER_BASELINE_POLICY", raising=False)
    monkeypatch.setattr(worker_module, "sample_hardware", lambda: {})
    monkeypatch.setattr(worker_module, "local_inventory", lambda verifier: {})
    monkeypatch.setattr(worker_module, "environment_identity", lambda verifier: None)
    (tmp_path / "lean-toolchain").write_text("leanprover/lean4:v4.36.0", encoding="utf-8")
    (tmp_path / "lake-manifest.json").write_bytes(b"{}")
    options = dict(worker_id="probe-worker", backend="lean", tier="basic", project_dir=str(tmp_path),
                   l1_sandbox="none", sandbox_external=True, selfcheck_interval=0)
    options.update(overrides)
    return VerifierWorker(url, token="fixture-token", **options)


def run_probe(worker):
    out = io.StringIO()
    code = worker_module.probe_host(worker, out=out)
    raw = out.getvalue()
    return code, json.loads(raw), raw


def test_probe_reports_success_when_all_three_steps_answer(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {"ok": True}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": None}),
    }
    with fake_host(routes) as (url, seen):
        worker = make_worker(url, tmp_path, monkeypatch)
        code, report, _raw = run_probe(worker)

    assert code == 0
    assert report["ok"] is True
    assert set(report["steps"]) == {"heartbeat", "admission", "claim"}
    assert all(step["ok"] for step in report["steps"].values())
    assert report["worker_id"] == "probe-worker"
    assert report["protocol_version"] == worker_module.WORKER_PROTOCOL
    assert [entry["path"].split("?", 1)[0] for entry in seen] == [HEARTBEAT, ADMISSION, CLAIM]
    assert seen[1]["path"] == ADMISSION + "?worker_id=probe-worker&tier=basic"
    claim = json.loads(seen[2]["body"])
    assert claim["only_own"] is True
    assert claim["wait_seconds"] == 0
    assert claim["kinds"] == ["L1", "AXIOMS"]
    assert claim["claim_id"]


def test_probe_succeeds_when_the_host_answers_with_no_job(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": None, "cooldown_until": None}),
    }
    with fake_host(routes) as (url, _seen):
        code, report, _raw = run_probe(make_worker(url, tmp_path, monkeypatch))
    assert code == 0
    assert report["steps"]["claim"] == {"ok": True, "claimed_job": False}


def test_probe_fails_when_the_heartbeat_is_rejected(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (400, {"error": "invalid verifier self-check measurement"}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": None}),
    }
    with fake_host(routes) as (url, seen):
        code, report, _raw = run_probe(make_worker(url, tmp_path, monkeypatch))

    assert code == 1
    assert report["ok"] is False
    assert report["steps"]["heartbeat"]["ok"] is False
    assert report["steps"]["heartbeat"]["http_status"] == 400
    assert "invalid verifier self-check measurement" in report["steps"]["heartbeat"]["body"]
    # The probe keeps probing: a rejected heartbeat must not hide the other steps.
    assert [entry["path"].split("?", 1)[0] for entry in seen] == [HEARTBEAT, ADMISSION, CLAIM]


def test_probe_fails_when_the_claim_is_rejected(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (400, {"error": "Lean L1 requires a heartbeat from a v2.10.0 or newer worker"}),
    }
    with fake_host(routes) as (url, _seen):
        code, report, _raw = run_probe(make_worker(url, tmp_path, monkeypatch))

    assert code == 1
    assert report["ok"] is False
    assert report["steps"]["heartbeat"]["ok"] is True
    assert report["steps"]["admission"]["ok"] is True
    assert report["steps"]["claim"]["ok"] is False
    assert report["steps"]["claim"]["http_status"] == 400
    assert "v2.10.0 or newer worker" in report["steps"]["claim"]["body"]


def test_probe_fails_when_the_admission_route_is_missing(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("POST", CLAIM): (200, {"job": None}),
    }
    with fake_host(routes) as (url, _seen):
        code, report, _raw = run_probe(make_worker(url, tmp_path, monkeypatch))
    assert code == 1
    assert report["steps"]["admission"]["ok"] is False
    assert report["steps"]["admission"]["http_status"] == 404


def test_probe_fails_when_the_host_is_unreachable(tmp_path, monkeypatch):
    worker = make_worker("http://127.0.0.1:1", tmp_path, monkeypatch)

    def unreachable(*args, **kwargs):
        raise ConnectionRefusedError("fixture unavailable")

    monkeypatch.setattr(worker, "_request", unreachable)
    monkeypatch.setattr(worker, "_post", unreachable)
    code, report, _raw = run_probe(worker)
    assert code == 1
    assert report["steps"]["heartbeat"]["ok"] is False
    assert "error" in report["steps"]["heartbeat"]


def test_probe_does_not_execute_a_claimed_job(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": {"job_id": "vj_probe_1", "lease_ttl": 60}}),
    }
    with fake_host(routes) as (url, _seen):
        worker = make_worker(url, tmp_path, monkeypatch)
        monkeypatch.setattr(worker, "_execute", lambda job: pytest.fail("probe executed a job"))
        code, report, _raw = run_probe(worker)
    assert code == 0
    assert report["steps"]["claim"]["claimed_job"] is True
    assert report["steps"]["claim"]["job_id"] == "vj_probe_1"
    assert "reclaims the lease" in report["steps"]["claim"]["warning"]


def test_probe_claims_even_when_run_once_would_return_before_claiming(tmp_path, monkeypatch):
    """Reverse self-check: the shipped bug is ``run_once`` returning early with exit 0.

    With dispatch paused the slot loop returns ``False`` without sending a
    claim, and ``--once`` would still exit 0. The probe must send the claim itself;
    if this implementation were reverted to ``run_once`` the wire log below would
    lose the claim and this test would fail.
    """
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": None}),
    }
    with fake_host(routes) as (url, seen):
        worker = make_worker(url, tmp_path, monkeypatch)
        worker._dispatch_paused = True
        assert worker.run_once() is False
        assert [entry["path"].split("?", 1)[0] for entry in seen] == []

        code, report, _raw = run_probe(worker)

    assert code == 0
    assert report["steps"]["claim"]["ok"] is True
    assert [entry["path"].split("?", 1)[0] for entry in seen] == [HEARTBEAT, ADMISSION, CLAIM]


def test_probe_does_not_leak_the_token(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (400, {"error": "denied"}),
    }
    with fake_host(routes) as (url, _seen):
        _code, _report, raw = run_probe(make_worker(url, tmp_path, monkeypatch))
    assert "fixture-token" not in raw


def test_probe_url_text_strips_userinfo_and_query():
    assert worker_module._probe_url_text("https://user:secret@host.example/path/?q=1") == \
        "https://host.example/path"


@pytest.mark.parametrize(("argv", "message"), [
    (["--probe-host", "--once"], "--probe-host already sends one heartbeat"),
    (["--probe-host", "--admission"], "--probe-host reads the admission policy itself"),
])
def test_probe_host_rejects_conflicting_modes(argv, message, capsys):
    with pytest.raises(SystemExit) as exit_info:
        worker_module.main(["--url", "https://example.invalid", "--token", "fixture-token", *argv])
    assert exit_info.value.code == 2
    assert message in capsys.readouterr().err


def test_probe_host_flag_is_accepted_by_the_parser():
    args = worker_module.worker_parser().parse_args(["--probe-host", "--url", "https://example.invalid"])
    assert args.probe_host is True


@pytest.mark.parametrize("retired", [False, True])
def test_probe_claim_uses_heartbeat_instance(tmp_path, monkeypatch, retired):
    routes = {
        ("POST", HEARTBEAT): (200, {"selfcheck_generation": 1}),
        ("GET", ADMISSION): (200, POLICY),
        ("POST", CLAIM): (200, {"job": None, "selfcheck_retired": retired}),
    }
    with fake_host(routes) as (url, seen):
        worker = make_worker(url, tmp_path, monkeypatch, selfcheck_interval=1800)
        code, report, _ = run_probe(worker)
    instance = json.loads(seen[0]["body"])["capabilities"]["selfcheck_instance"]
    assert instance and json.loads(seen[2]["body"])["instance_id"] == instance
    assert code == int(retired)
    assert report["steps"]["claim"]["ok"] is (not retired)


def test_retired_heartbeat_stops_probe_claim(tmp_path, monkeypatch):
    routes = {
        ("POST", HEARTBEAT): (200, {"selfcheck_retired": True}),
        ("GET", ADMISSION): (200, POLICY),
    }
    with fake_host(routes) as (url, seen):
        code, report, _ = run_probe(make_worker(url, tmp_path, monkeypatch, selfcheck_interval=1800))
    assert code == 1
    assert not report["steps"]["heartbeat"]["ok"]
    assert all(entry["path"] != CLAIM for entry in seen)


def test_extension_timeout_only_falls_back_for_personal_lean(tmp_path, monkeypatch):
    personal = make_worker("https://example.org", tmp_path, monkeypatch, only_own=True, selfcheck_interval=60)
    shared = make_worker("https://example.org", tmp_path, monkeypatch, selfcheck_interval=60)
    scans = []

    def inventory(verifier, required_modules=None):
        scans.append(required_modules)
        if required_modules is None:
            raise TimeoutError("extension scan")
        return {"toolchain": "leanprover/lean4:v4.36.0"}

    monkeypatch.setattr(worker_module, "local_inventory", inventory)
    library = tmp_path / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
    library.parent.mkdir(parents=True)
    library.touch()
    basic = personal._heartbeat_inventory()
    assert basic == {"toolchain": "leanprover/lean4:v4.36.0", "mathlib_available": True}
    assert personal._heartbeat_inventory() == basic
    assert scans == [None, (), ()]
    assert personal.only_own and not personal.participant
    with pytest.raises(TimeoutError):
        shared._heartbeat_inventory()


def test_shared_participant_stops_claiming_after_host_rollback(tmp_path, monkeypatch):
    monkeypatch.setenv("PROOFMESH_PARTICIPANT", "1")
    monkeypatch.delenv("PROOFMESH_CONTAINER_READINESS", raising=False)
    worker = make_worker("https://example.org", tmp_path, monkeypatch, selfcheck_interval=60)
    monkeypatch.setattr(worker, "_heartbeat_inventory", lambda: {})
    monkeypatch.setattr(worker._memory_pressure, "status", lambda: {"paused": False})
    worker._selfcheck_result = {"id": "checked", "checks": {"L1": {"ok": True}, "L1_MATHLIB": {"ok": True}}}
    worker._selfcheck_due = float("inf")
    heartbeat = {}
    claims = []

    def post(path, payload, **kwargs):
        if path == "heartbeat":
            assert payload["capabilities"]["participant_shared_drafts"] is True
            return heartbeat
        assert path == "jobs/claim"
        claims.append(payload["only_own"])
        return {"job": None}

    monkeypatch.setattr(worker, "_post", post)
    for reply, expected in [({}, []), ({"participant_shared_drafts": True}, [False]),
                            ({}, [False]), ({"participant_shared_drafts": True}, [False, False])]:
        heartbeat = reply
        worker._heartbeat()
        worker.run_once()
        assert claims == expected
