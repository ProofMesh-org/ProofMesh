"""Contract tests for worker.pyz packaging, token-file handling, and Dockerfile."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import zipfile

import pytest

import proofmesh.admission as admission_module
import proofmesh.worker as worker_module
from proofmesh.worker import read_token_file, request_host_json, VerifierWorker
from proofmesh.worker_version import WORKER_PROTOCOL

ROOT = Path(__file__).resolve().parents[1]
FORBIDDEN_HOST_MODS = {"db", "service", "server", "rpc", "verifier_pool", "queue_backend", "submissions", "exploration"}


def _load_script(name):
    """Import ``scripts/<name>.py`` as a module without installing it."""
    spec = importlib.util.spec_from_file_location(f"{name}_under_test", ROOT / "scripts" / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


build_worker = _load_script("build_worker")


def test_build_worker_zipapp_is_host_free_and_runnable(tmp_path):
    result = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_worker.py"), "--out", str(tmp_path)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    manifest = json.loads((tmp_path / "worker-bundle.json").read_text(encoding="utf-8"))
    assert manifest["schema"] == 1
    assert manifest["protocol"] == {"min": WORKER_PROTOCOL, "max": WORKER_PROTOCOL}
    assert manifest["files"]["worker.pyz"]["sha256"]
    assert not (set(manifest["modules"]) & FORBIDDEN_HOST_MODS)
    assert "goldbach_sources" in manifest["modules"]
    assert "goldbach_runtime" not in manifest["modules"]
    with zipfile.ZipFile(tmp_path / "worker.pyz") as archive:
        names = set(archive.namelist())
    assert {"__main__.py", "proofmesh/worker.py", "proofmesh/redirect.py", "proofmesh/worker_version.py", "proofmesh/hardware.py"} <= names
    assert not any(n.startswith(("proofmesh/db", "proofmesh/server")) for n in names)

    ver = subprocess.run([sys.executable, "-I", str(tmp_path / "worker.pyz"), "--version"], capture_output=True, text=True, timeout=30)
    assert ver.returncode == 0 and ver.stdout.strip() == manifest["worker_version"]

    hlp = subprocess.run([sys.executable, "-I", str(tmp_path / "worker.pyz"), "--help"], capture_output=True, text=True, timeout=30)
    assert hlp.returncode == 0 and "--token-file" in hlp.stdout


def test_build_worker_runtime_metadata_and_tier_validation(tmp_path):
    runtime_path = tmp_path / "runtime.json"
    image = "ghcr.io/proofmesh/verifier@sha256:" + "a" * 64
    runtime = {"backend": "docker", "tier": "heavy", "images": {"l1": image}}
    runtime_path.write_text(json.dumps(runtime), encoding="utf-8")
    ok = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_worker.py"), "--out", str(tmp_path / "ok"), "--runtime-json", str(runtime_path)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert ok.returncode == 0, ok.stderr
    manifest = json.loads((tmp_path / "ok" / "worker-bundle.json").read_text(encoding="utf-8"))
    assert image not in json.dumps(manifest["argv"])
    assert manifest["argv"][manifest["argv"].index("--tier") + 1] == "heavy"

    runtime_path.write_text(json.dumps({"tier": "gpu"}), encoding="utf-8")
    bad = subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "build_worker.py"), "--out", str(tmp_path / "bad"), "--runtime-json", str(runtime_path)],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert bad.returncode == 2 and "runtime tier must be basic or heavy" in bad.stderr


def test_worker_token_file_and_url_validation(tmp_path):
    path = tmp_path / "token"
    path.write_text("secret\n", encoding="utf-8")
    if os.name == "posix":
        path.chmod(0o644)
        with pytest.raises(ValueError, match="chmod 600"):
            read_token_file(path)
    path.chmod(0o600)
    assert read_token_file(path) == "secret"

    path.write_text("\n", encoding="utf-8")
    with pytest.raises(ValueError, match="empty"):
        read_token_file(path)

    with pytest.raises(SystemExit) as exc:
        worker_module.main(["--token", "secret", "--token-file", str(path)])
    assert exc.value.code == 2

    with pytest.raises(ValueError, match="http"):
        request_host_json("ftp://example.invalid", "secret", "/api/verifiers/admission")


def test_worker_rejects_incomplete_verification_wire_before_execution():
    missing_imports = {
        "kind": "L1",
        "backend": "mock",
        "source": "theorem goal : True := by trivial\n",
        "target_module": None,
        "expected_signature": "theorem goal : True",
        "allow_sorry": False,
    }
    assert VerifierWorker._job_wire_errors(missing_imports) == ["allowed_imports"]

    missing_axiom_target = {
        "kind": "AXIOMS",
        "backend": "lean",
        "source": "theorem goal : True := by trivial\n",
        "allowed_imports": [],
    }
    assert VerifierWorker._job_wire_errors(missing_axiom_target) == ["audit_target"]

    malformed_source = {
        **missing_imports,
        "allowed_imports": [],
        "source": None,
        "backend": "unknown",
    }
    assert VerifierWorker._job_wire_errors(malformed_source) == [
        "backend (must be lean or mock)",
        "source (must be text)",
    ]


def test_worker_incomplete_wire_returns_retryable_transport_receipt():
    worker = object.__new__(VerifierWorker)
    worker.verifier = type("VerifierStub", (), {"backend": "mock"})()
    job = {
        "kind": "L1",
        "backend": "mock",
        "source": "theorem goal : True := by trivial\n",
        "target_module": None,
        "expected_signature": "theorem goal : True",
        "allow_sorry": False,
        "supports_failure_provenance": True,
        "supports_execution_classes": True,
    }
    completion = worker._verification_result(job)
    result = completion["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["retryable"] is True
    assert result["counts_toward_job_outcome"] is False
    assert result["compiler_checked"] is False
    assert "allowed_imports" in result["diagnostic"]


def test_worker_non_object_wire_returns_retryable_transport_receipt():
    worker = object.__new__(VerifierWorker)
    worker.verifier = type("VerifierStub", (), {"backend": "mock"})()
    completion = worker._verification_result(None)
    result = completion["result"]
    assert result["ok"] is False
    assert result["compiler_checked"] is False
    assert "job must be an object" in result["diagnostic"]


def _leased_verification_job():
    return {
        "job_id": "job-1",
        "lease_epoch": 1,
        "lease_ttl": 60,
        "kind": "L1",
        "backend": "mock",
        "source": "theorem goal : True := by trivial\n",
        "target_module": None,
        "expected_signature": "theorem goal : True",
        "allow_sorry": False,
        "allowed_imports": [],
        "supports_failure_provenance": True,
        "supports_execution_classes": True,
    }


@pytest.mark.parametrize(("error", "expected"), [
    (subprocess.TimeoutExpired(["private-launcher", "private-source"], 5), "RESOURCE_LIMIT"),
    (PermissionError(13, "permission denied", "private-source"), "ENV_FAULT"),
])
def test_worker_fallback_sanitizes_verification_process_exceptions(monkeypatch, error, expected):
    worker = object.__new__(VerifierWorker)
    worker.verifier = type("VerifierStub", (), {"backend": "lean"})()

    def fail(_job):
        raise error

    monkeypatch.setattr(worker, "_execute", fail)
    completion = worker._verification_result({**_leased_verification_job(), "backend": "lean"})
    result = completion["result"]
    assert result["execution_class"] == expected
    assert result["retryable"] and not result["counts_toward_job_outcome"]
    assert "private-" not in str(completion)


@pytest.fixture
def claim_worker(monkeypatch):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    responses, posts = [], []

    def post(path, payload, timeout=10):
        posts.append((path, payload))
        if path == "jobs/claim":
            return responses.pop(0)
        assert path == "jobs/job-1/complete"
        return {}

    def unexpected_execution(job):
        pytest.fail("malformed wire job reached compiler execution")

    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker, "_execute", unexpected_execution)
    return worker, responses, posts


@pytest.mark.parametrize("field", ["job_id", "lease_epoch", "lease_ttl"])
def test_run_once_discards_claim_without_lease_fields(claim_worker, field):
    worker, responses, posts = claim_worker
    job = _leased_verification_job()
    del job[field]
    responses.extend([{"job": job}, {"job": None}])
    assert worker.run_once() is False
    assert worker.run_once() is False
    assert [path for path, _ in posts] == ["jobs/claim", "jobs/claim"]
    assert worker._active == worker._in_flight == 0
    assert worker._claim_ids.value is None


@pytest.mark.parametrize("job", [False, 1, "bad job", [], ["bad job"]])
def test_run_once_discards_non_object_job(claim_worker, job):
    worker, responses, posts = claim_worker
    responses.extend([{"job": job}, {"job": None}])
    assert worker.run_once() is False
    assert worker.run_once() is False
    assert [path for path, _ in posts] == ["jobs/claim", "jobs/claim"]
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize("response", [None, False, 1, "bad response", [], {}])
def test_run_once_discards_invalid_claim_response(claim_worker, response):
    worker, responses, posts = claim_worker
    responses.extend([response, {"job": None}])
    assert worker.run_once() is False
    assert worker.run_once() is False
    assert [path for path, _ in posts] == ["jobs/claim", "jobs/claim"]
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize(("field", "value"), [
    ("job_id", None), ("job_id", ""), ("job_id", 1),
    ("lease_epoch", None), ("lease_epoch", "1"),
    ("lease_epoch", True), ("lease_epoch", -1),
    ("lease_ttl", None), ("lease_ttl", "60"), ("lease_ttl", True),
    ("lease_ttl", 0), ("lease_ttl", -1),
    ("lease_ttl", float("inf")), ("lease_ttl", float("nan")),
    ("lease_ttl", 10 ** 1000),
])
def test_run_once_discards_unusable_lease(claim_worker, field, value):
    worker, responses, posts = claim_worker
    job = {**_leased_verification_job(), field: value}
    responses.append({"job": job})
    assert worker.run_once() is False
    assert [path for path, _ in posts] == ["jobs/claim"]
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize("imports", [None, "Mathlib", [None], [1], [{}], [[]], ["Mathlib", None]])
def test_run_once_returns_transport_for_malformed_imports(claim_worker, imports):
    worker, responses, posts = claim_worker
    responses.append({"job": {**_leased_verification_job(), "allowed_imports": imports}})
    assert worker.run_once() is True
    path, completion = posts[-1]
    assert path == "jobs/job-1/complete"
    assert completion["lease_epoch"] == 1
    result = completion["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["retryable"] is True
    assert result["counts_toward_job_outcome"] is False
    assert result["compiler_checked"] is False
    assert "allowed_imports" in result["diagnostic"]
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize(("kind", "field"), [("L1", "allowed_imports"), ("AXIOMS", "audit_target")])
def test_run_once_returns_transport_for_missing_verification_input(claim_worker, kind, field):
    worker, responses, posts = claim_worker
    job = {**_leased_verification_job(), "kind": kind, "audit_target": "goal"}
    del job[field]
    responses.append({"job": job})
    assert worker.run_once() is True
    result = posts[-1][1]["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["compiler_checked"] is False
    assert field in result["diagnostic"]


@pytest.mark.parametrize("field", ["overlay_modules", "required_imports", "required_modules"])
@pytest.mark.parametrize("value", [None, "Mathlib", {}, 1, [None], [1], [{}], [[]], ["Mathlib", None]])
@pytest.mark.parametrize("profile", [{}, {"overlay_profile": None}, {"overlay_profile": "profile-1"}],
                         ids=["no-profile", "null-profile", "with-profile"])
def test_run_once_returns_transport_for_malformed_extension_lists(claim_worker, monkeypatch, field, value, profile):
    worker, responses, posts = claim_worker
    job = {**_leased_verification_job(), **profile,
           "overlay_modules": [], "required_imports": [], "required_modules": [], field: value}
    valid_job = _leased_verification_job()
    responses.extend([{"job": job}, {"job": valid_job}])

    def unexpected_fetch(ref):
        pytest.fail("malformed wire job reached overlay fetching")

    monkeypatch.setattr(worker, "_fetch_overlay", unexpected_fetch)
    assert worker.run_once() is True
    path, completion = posts[-1]
    assert path == "jobs/job-1/complete"
    assert completion["lease_epoch"] == 1
    result = completion["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["retryable"] is True
    assert result["counts_toward_job_outcome"] is False
    assert result["compiler_checked"] is False
    assert field in result["diagnostic"]
    assert completion["environment_verified"] is False
    assert worker._active == worker._in_flight == 0

    executed = []

    def execute(job):
        executed.append(job)
        return VerifierWorker._execute(worker, job)

    monkeypatch.setattr(worker, "_execute", execute)
    assert worker.run_once() is True
    assert executed == [valid_job]
    assert posts[-1][1]["result"]["ok"] is True
    assert [path for path, _ in posts] == ["jobs/claim", "jobs/job-1/complete"] * 2
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize("profile", [{}, {"overlay_profile": None}, {"overlay_profile": "profile-1"}],
                         ids=["no-profile", "null-profile", "with-profile"])
@pytest.mark.parametrize("modules", [[], ["Mathlib"]])
def test_worker_accepts_valid_extension_lists(profile, modules):
    job = {**_leased_verification_job(), **profile,
           "overlay_modules": modules, "required_imports": modules, "required_modules": modules}
    assert VerifierWorker._job_wire_errors(job) == []


@pytest.mark.parametrize(("fingerprint", "job_fields", "diagnostic"), [
    ("bad fingerprint", {"baseline_id": "base-1"}, "environment_fingerprint"),
    ([], {"baseline_id": "base-1"}, "environment_fingerprint"),
    (1, {"baseline_id": "base-1"}, "environment_fingerprint"),
    ({"toolchain": "lean-v1", "module_builds": []}, {}, "baseline_id"),
    ({"toolchain": "lean-v1", "module_builds": []}, {"baseline_id": None}, "baseline_id"),
    ({"toolchain": "lean-v1", "module_builds": [{}]}, {"baseline_id": "base-1"}, "module_builds"),
])
def test_run_once_returns_transport_for_malformed_lean_environment_fingerprint(
        claim_worker, monkeypatch, fingerprint, job_fields, diagnostic):
    worker, responses, posts = claim_worker
    worker.verifier.backend = "lean"
    # The wire-format test needs to reach claim even on a memory-constrained CI runner.
    monkeypatch.setattr(worker._memory_pressure, "status", lambda: {"paused": False})
    monkeypatch.setattr(worker_module, "sample_memory", lambda: None)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda verifier: {"toolchain": "lean-v1", "module_builds": []})
    bad_job = {**_leased_verification_job(), **job_fields, "backend": "lean",
               "environment_fingerprint": fingerprint}
    next_job = {**_leased_verification_job(), "backend": "lean"}
    responses.extend([{"job": bad_job}, {"job": next_job}])

    assert worker.run_once() is True
    path, completion = posts[-1]
    assert path == "jobs/job-1/complete"
    result = completion["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["retryable"] is True
    assert result["counts_toward_job_outcome"] is False
    assert result["compiler_checked"] is False
    assert diagnostic in result["diagnostic"]
    assert completion["environment_verified"] is False
    assert worker._active == worker._in_flight == 0

    executed = []

    def execute(job):
        executed.append(job)
        job["_environment_confirmed"] = None
        return worker_module.VerifyResult(True, True, [], "", "", 0, None, "lean", True)

    monkeypatch.setattr(worker, "_execute", execute)
    assert worker.run_once() is True
    assert executed == [next_job]
    assert posts[-1][1]["result"]["ok"] is True
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize("field", ["overlay_modules", "required_imports", "required_modules"])
def test_worker_requires_extension_lists_with_profile(field):
    job = {**_leased_verification_job(), "overlay_profile": "profile-1",
           "overlay_modules": [], "required_imports": [], "required_modules": []}
    del job[field]
    assert VerifierWorker._job_wire_errors(job) == [field]


@pytest.mark.parametrize("remaining", ["60", True, [], {}, -1, float("inf"), float("nan"), 10 ** 1000])
def test_run_once_returns_transport_for_malformed_budget(claim_worker, remaining):
    worker, responses, posts = claim_worker
    job = {**_leased_verification_job(), "remaining_seconds": remaining}
    responses.extend([{"job": job}, {"job": None}])
    assert worker.run_once() is True
    result = posts[-1][1]["result"]
    assert result["execution_class"] == "TRANSPORT"
    assert result["counts_toward_job_outcome"] is False
    assert result["compiler_checked"] is False
    assert "remaining_seconds" in result["diagnostic"]
    assert worker.run_once() is False
    assert worker._active == worker._in_flight == 0


@pytest.mark.parametrize(("queue", "identity", "result_method"), [
    ("jobs", "job_id", "_verification_result"),
    ("certificates", "task_id", "_certificate_result"),
    ("builds", "build_key", "_module_build_result"),
])
def test_run_once_preserves_valid_claim_routing(monkeypatch, queue, identity, result_method):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    monkeypatch.setattr(worker, "_claim_session", lambda: ({}, "heavy" if queue == "certificates" else "basic"))
    worker.build_enabled = queue == "builds"
    job = {identity: "leased-1", "lease_epoch": 1, "lease_ttl": 60, "merge_version": 2}
    result = {"test_result": True}
    monkeypatch.setattr(worker, result_method, lambda job, *args: result)
    posts = []

    def post(path, payload, timeout=10):
        posts.append((path, payload))
        if path == queue + "/claim":
            return {"build" if queue == "builds" else "job": job}
        assert path == queue + "/leased-1/complete"
        return {}

    monkeypatch.setattr(worker, "_post", post)
    assert worker.run_once() is True
    assert [path for path, _ in posts] == [queue + "/claim", queue + "/leased-1/complete"]
    ownership = {"worker_id": worker.worker_id, "lease_epoch": 1}
    if queue == "certificates":
        ownership["merge_version"] = 2
    assert posts[-1][1] == {**ownership, **result}
    assert worker._active == worker._in_flight == 0


# BRK-6: ``--backend`` is gone from the contract.  A worker-bundle.json written
# before the removal must keep starting (``--dev-mock`` is the only mock switch)
# and a verifier.json that still says ``"backend": "mock"`` must not silently keep
# a production Worker on mock.  These are contract tests, not behaviour tests:
# they pin the argv/flag/config mapping that operators depend on.


class _FakeWorker:
    """Stand-in for ``VerifierWorker`` that records the constructor backend."""

    instances = []

    def __init__(self, *args, **kwargs):
        self.args = args
        self.kwargs = kwargs
        self.stop_event = threading.Event()
        self.stop_event.set()
        type(self).instances.append(self)

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def _heartbeat(self):
        pass

    def _drain_and_upgrade(self):
        pass

    def run_once(self, *args, **kwargs):
        return False


@pytest.fixture
def fake_worker(monkeypatch):
    instances = []
    monkeypatch.setattr(worker_module, "VerifierWorker", type("Fake", (_FakeWorker,), {"instances": instances}))
    return instances


def _config_file(tmp_path, payload):
    path = tmp_path / "verifier.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    if os.name == "posix":
        path.chmod(0o600)
    return path


@pytest.mark.parametrize(("runtime", "expect_mock"), [
    ({"backend": "lean"}, False),
    ({"backend": "mock"}, True),
    ({}, False),
])
def test_runtime_argv_never_emits_legacy_backend(runtime, expect_mock):
    argv = build_worker.runtime_argv(dict(runtime))
    assert "--backend" not in argv
    assert ("--dev-mock" in argv) is expect_mock


def test_worker_replays_one_claim_and_one_compilation_after_lost_replies(monkeypatch):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    requests = {"heartbeat": [], "jobs/claim": [], "jobs/job-1/complete": []}
    failures = {"heartbeat": 2, "jobs/claim": 1, "jobs/job-1/complete": 1}
    executions, waits = [], []

    def post(path, payload, timeout=10):
        deliveries = requests[path]
        deliveries.append((json.loads(json.dumps(payload)), timeout))
        if len(deliveries) == failures[path]:
            raise ConnectionResetError("lost reply")
        if path == "heartbeat":
            return {"ok": True, "verification_replay": True}
        if path == "jobs/claim":
            return {"job": _leased_verification_job()}
        return {"ok": True}

    def run(job, lease_lost):
        executions.append(job["job_id"])
        return {"result": {"ok": True, "backend": "mock"}}

    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker, "_hardware_for_heartbeat", lambda: None)
    monkeypatch.setattr(worker, "_verification_result", run)
    monkeypatch.setattr(worker.stop_event, "wait", waits.append)
    worker._heartbeat()
    worker._heartbeat()
    assert worker.run_once(wait_seconds=15)
    assert executions == ["job-1"]
    (first, first_timeout), (retry, retry_timeout) = requests["jobs/claim"]
    assert first["wait_seconds"] == 15 and first["claim_id"]
    assert retry == dict(first, wait_seconds=0)
    assert first_timeout == 15 + worker_module.REPLAY_TIMEOUT
    assert retry_timeout == worker_module.REPLAY_TIMEOUT
    assert len(requests["heartbeat"]) == 3
    assert requests["heartbeat"][1][0] == requests["heartbeat"][2][0]
    first, retry = requests["jobs/job-1/complete"]
    assert first == retry
    assert first[0]["lease_epoch"] == 1
    assert worker._active == worker._in_flight == 0
    assert len(waits) == 3 and all(0.125 <= delay <= 0.25 for delay in waits)


@pytest.mark.parametrize("marker", [None, False, 1, "true"])
def test_worker_does_not_assume_old_hosts_can_replay(monkeypatch, marker):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    worker._verification_replay = True
    seen = []

    def post(path, payload, timeout=10):
        if path == "heartbeat":
            return {"ok": True, "verification_replay": marker}
        seen.append((path, payload, timeout))
        raise ConnectionResetError()

    monkeypatch.setattr(worker, "_hardware_for_heartbeat", lambda: None)
    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker.stop_event, "wait", lambda _: pytest.fail("unexpected retry"))
    worker._heartbeat()
    with pytest.raises(ConnectionResetError):
        worker.run_once(wait_seconds=15)
    assert len(seen) == 1
    assert seen[0][0] == "jobs/claim" and seen[0][2] == 25
    assert worker._claim_ids.value == seen[0][1]["claim_id"]


@pytest.mark.parametrize("code", [400, 401, 403, 409, 429])
def test_verification_replay_respects_http_rejection(monkeypatch, code):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    worker._verification_replay = True
    seen = []

    def post(path, payload, timeout=10):
        seen.append(path)
        if path == "jobs/claim":
            return {"job": _leased_verification_job()}
        raise worker_module.HTTPError("", code, "rejected", {}, None)

    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker, "_verification_result", lambda *_: {"result": {"ok": True}})
    monkeypatch.setattr(worker.stop_event, "wait", lambda _: pytest.fail("unexpected retry"))
    with pytest.raises(worker_module.HTTPError) as caught:
        worker.run_once()
    assert caught.value.code == code
    assert seen == ["jobs/claim", "jobs/job-1/complete"]


def test_verification_retry_has_one_deadline_and_no_further_legacy_loop(monkeypatch):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    worker._verification_replay = True
    clock, timeouts, delays = [100.0], [], []

    def post(path, payload, timeout=10):
        if path == "jobs/claim":
            return {"job": _leased_verification_job()}
        timeouts.append(timeout)
        clock[0] += timeout
        raise worker_module.HTTPError("", 502, "unavailable", {}, None)

    def wait(delay):
        delays.append(delay)
        clock[0] += delay

    monkeypatch.setattr(worker_module.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(worker_module.random, "uniform", lambda low, high: high)
    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker, "_verification_result", lambda *_: {"result": {"ok": True}})
    monkeypatch.setattr(worker.stop_event, "wait", wait)
    with pytest.raises(worker_module.HTTPError):
        worker.run_once()
    assert delays == [0.25, 0.5]
    assert timeouts == [1.5, 1.5, 0.75]
    assert clock[0] == 100.0 + worker_module.REPLAY_BUDGET
    assert worker._active == worker._in_flight == 0


def test_retry_stops_on_shutdown_or_downgrade(monkeypatch):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    calls = []

    def post(path, payload, timeout=10):
        calls.append(path)
        raise ConnectionResetError()

    def downgrade(_delay):
        worker._verification_replay = False

    monkeypatch.setattr(worker, "_post", post)
    for wait in [lambda _: True, downgrade]:
        worker._verification_replay = True
        monkeypatch.setattr(worker.stop_event, "wait", wait)
        with pytest.raises(ConnectionResetError):
            worker._post_replayable("jobs/job-1/heartbeat", {})
    assert calls == ["jobs/job-1/heartbeat"] * 2


@pytest.mark.parametrize(("path", "bad", "good"), [
    ("jobs/claim", {"job": {"lease_epoch": 1}}, {"job": None}),
    ("jobs/job-1/complete", {}, {"ok": True}),
    ("heartbeat", None, {"ok": True}),
])
def test_negotiated_replay_requires_a_valid_reply(monkeypatch, path, bad, good):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    worker._verification_replay = True
    replies = iter([bad, good])
    waits = []
    monkeypatch.setattr(worker, "_post", lambda *a, **k: next(replies))
    monkeypatch.setattr(worker.stop_event, "wait", waits.append)
    assert worker._post_replayable(path, {}) == good
    assert len(waits) == 1


@pytest.mark.parametrize("certificate", [True, False])
def test_verified_retry_does_not_replay_other_queue_claims(monkeypatch, certificate):
    worker = VerifierWorker("http://127.0.0.1:9", backend="mock", selfcheck_interval=0)
    worker._verification_replay = True
    worker.build_enabled = True
    paths = []

    def post(path, payload, timeout=10):
        paths.append(path)
        raise ConnectionResetError()

    monkeypatch.setattr(worker, "_claim_session", lambda: ({}, "heavy" if certificate else "basic"))
    monkeypatch.setattr(worker, "_post", post)
    monkeypatch.setattr(worker.stop_event, "wait", lambda _: pytest.fail("unexpected retry"))
    with pytest.raises(ConnectionResetError):
        worker.run_once()
    assert paths == ["certificates/claim" if certificate else "builds/claim"]
