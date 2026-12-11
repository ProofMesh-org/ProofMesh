"""The Worker's one-shot Host compatibility probe (``--probe-host``).

``--once`` cannot prove that a Host answered the three control-plane calls: the
slot loop returns ``False`` before sending a claim whenever the compile slot is
busy, memory pressure pauses dispatch or a self-check is still pending, and the
CLI discards that value. These tests pin the replacement: every step must hit the
wire and a non-2xx answer must fail the probe.
"""

import io
import json
import socket
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import ProxyHandler

import pytest

from proofmesh import worker as worker_module
from proofmesh.http_transport import build_opener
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
    # The fake Host is loopback; bypass any proxy configured for the test machine.
    monkeypatch.setattr(worker_module, "build_opener",
                        lambda *handlers: build_opener(ProxyHandler({}), *handlers))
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
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    code, report, _raw = run_probe(make_worker(f"http://127.0.0.1:{port}", tmp_path, monkeypatch))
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

    With a retired self-check the slot loop returns ``False`` without sending a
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
        worker._selfcheck_retired = True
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
