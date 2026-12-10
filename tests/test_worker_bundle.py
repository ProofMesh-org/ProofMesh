"""Contract tests for worker.pyz packaging, token-file handling, Dockerfile, and Rust layer gate."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import zipfile

import pytest

import proofmesh.worker as worker_module
from proofmesh.worker import read_token_file, request_host_json
from proofmesh.worker_version import WORKER_PROTOCOL

ROOT = Path(__file__).resolve().parents[1]
FORBIDDEN_HOST_MODS = {"db", "service", "server", "rpc", "verifier_pool", "queue_backend", "submissions", "exploration"}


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
    with zipfile.ZipFile(tmp_path / "worker.pyz") as archive:
        names = set(archive.namelist())
    assert {"__main__.py", "proofmesh/worker.py", "proofmesh/redirect.py", "proofmesh/worker_version.py"} <= names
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


def test_repo_gates_rust_layers_and_verifier_image():
    for cmd in (
        [sys.executable, str(ROOT / "scripts" / "check_rust_layers.py")],
        [sys.executable, str(ROOT / "scripts" / "check_rust_layers.py"), "--self-test"],
        [sys.executable, str(ROOT / "scripts" / "check_verifier_image.py"), str(ROOT / "deploy" / "Dockerfile.verifier")],
    ):
        res = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, timeout=60)
        assert res.returncode == 0, res.stdout + res.stderr
