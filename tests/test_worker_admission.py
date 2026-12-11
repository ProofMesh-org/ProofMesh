"""Worker-side diagnostics for local verifier admission failures."""

import hashlib
import time
from dataclasses import replace

import pytest

from proofmesh import worker as worker_module
from proofmesh.verifier import VerifyResult
from proofmesh.worker import VerifierWorker


@pytest.fixture
def admission_worker(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_LEAN_BIN", raising=False)
    monkeypatch.delenv("PROOFMESH_WORKER_BASELINE_POLICY", raising=False)
    toolchain = "leanprover/lean4:v4.36.0"
    (tmp_path / "lean-toolchain").write_text(toolchain, encoding="utf-8")
    manifest = b"{}"
    (tmp_path / "lake-manifest.json").write_bytes(manifest)
    worker = VerifierWorker(
        "https://example.invalid", token="fixture", backend="lean", tier="heavy",
        admission=True, project_dir=str(tmp_path), l1_sandbox="none", sandbox_external=True,
        selfcheck_interval=0, l2_timeout=90, overlay_cache=tmp_path / "overlays",
        compile_lock_path=tmp_path / "compiler.lock",
    )
    source = "import Std\ntheorem proofMeshChallenge : True := by trivial\n"
    policy = {
        "baseline_id": "fixture-baseline",
        "baseline": {"lean_toolchain": toolchain, "lake_manifest_sha256": hashlib.sha256(manifest).hexdigest()},
        "probes": {"private_project_label": ["Std"]},
        "admission_challenge": {
            "challenge_id": "fixture-challenge", "nonce": "fixture-nonce",
            "probe": {"source": source, "declaration": "proofMeshChallenge", "allowed_imports": ["Std"],
                      "source_sha256": hashlib.sha256(source.encode()).hexdigest()},
        },
    }
    monkeypatch.setattr(worker, "_heartbeat", lambda: None)
    monkeypatch.setattr(worker, "_request", lambda path: policy)
    return worker, policy


@pytest.mark.parametrize(
    ("failed_stage", "expected_stages"),
    [
        ("challenge", ["challenge"]),
        ("baseline", ["challenge"]),
        ("L1 compilation", ["challenge", "L1 compilation"]),
        ("L2 preflight", ["challenge", "L1 compilation", "L2 preflight"]),
        ("certificate export", ["challenge", "L1 compilation", "L2 preflight", "certificate export"]),
    ],
)
def test_daemon_reports_safe_admission_stage(admission_worker, monkeypatch, caplog, failed_stage, expected_stages):
    worker, policy = admission_worker
    sensitive = "private diagnostic line\nAuthorization: Bearer test-placeholder"
    failure = replace(VerifyResult.failure("lean", sensitive), execution_class="RESOURCE_LIMIT")
    success = replace(failure, ok=True, compiler_checked=True, execution_class=None)
    stages = []

    def compile(stage):
        stages.append(stage)
        return failure if failed_stage == stage else success

    def certificate(*args):
        compile("certificate export")
        if failed_stage == "certificate export":
            raise ValueError(sensitive)

    def run_once(wait_seconds):
        try:
            worker._claim_session()
        finally:
            worker.stop_event.set()

    def unexpected_grant(*args):
        pytest.fail("a failed admission probe must never ask the Host for a grant")

    if failed_stage == "baseline":
        policy["baseline"]["lake_manifest_sha256"] = "0" * 64
    monkeypatch.setattr(worker.verifier, "verify", lambda *args, allow_sorry, **kwargs:
                        compile("L1 compilation" if allow_sorry else "challenge"))
    monkeypatch.setattr(worker.verifier, "preflight", lambda *a, **k: compile("L2 preflight"))
    monkeypatch.setattr(worker_module.goldbach, "certificate", certificate)
    monkeypatch.setattr(worker, "run_once", run_once)
    monkeypatch.setattr(worker, "_post", unexpected_grant)

    worker._loop()

    assert stages == expected_stages
    assert f"admission {failed_stage} failed" in caplog.text
    assert "retrying" in caplog.text
    if failed_stage in {"challenge", "L1 compilation", "L2 preflight"}:
        assert "RESOURCE_LIMIT" in caplog.text
    for detail in ("private diagnostic line", "test-placeholder", "private_project_label", "fixture-nonce"):
        assert detail not in caplog.text


def test_successful_challenge_posts_evidence_and_reuses_grant(admission_worker, monkeypatch):
    worker, policy = admission_worker
    success = replace(VerifyResult.failure("lean", ""), ok=True, compiler_checked=True)
    monkeypatch.setattr(worker.verifier, "verify", lambda *a, **k: success)
    monkeypatch.setattr(worker.verifier, "preflight", lambda *a, **k: success)
    monkeypatch.setattr(worker_module.goldbach, "certificate", lambda *a: None)
    uploads = []

    def grant(path, payload):
        uploads.append((path, payload))
        now = time.time()
        return {"session": "fixture-session", "server_time": now, "expires_at": now + 900}

    monkeypatch.setattr(worker, "_post", grant)
    for _ in range(2):
        assert worker._claim_session() == ({"session": "fixture-session"}, "heavy")

    assert len(uploads) == 1
    path, payload = uploads[0]
    assert path == "admission"
    assert payload["probes"] == {"private_project_label": True, "L2": True, "CERTIFICATE": True}
    challenge = payload["challenge"]
    assert challenge["ok"] and challenge["compiler_checked"]
    assert challenge["source_sha256"] == policy["admission_challenge"]["probe"]["source_sha256"]
