"""Contract tests for pm-lake-merge Release packaging and one-click Docker kit."""
from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
LINUX = pytest.mark.skipif(sys.platform != "linux", reason="Linux shell check")


def test_build_host_and_verifier_kit_include_pm_lake_merge():
    build_wf = yaml.load(
        (ROOT / ".github/workflows/build-host.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    build_step = next(
        s["run"]
        for s in build_wf["jobs"]["build"]["steps"]
        if "Build static Host" in str(s.get("name", ""))
    )
    assert "--bin pm-lake-merge" in build_step
    assert "release/pm-lake-merge" in build_step

    pkg_sh = (ROOT / "deploy/verifier-lanes/package.sh").read_text(encoding="utf-8")
    assert "pm-lake-merge" in pkg_sh
    assert '"$kit/bin/pm-lake-merge" --help' in pkg_sh


def test_lake_merge_dockerfile_shares_pinned_lean_mathlib_base():
    verifier_df = (ROOT / "deploy/verifier/Dockerfile").read_text(encoding="utf-8")
    lake_df = (ROOT / "deploy/lake-merge/Dockerfile").read_text(encoding="utf-8")

    verifier_from = re.findall(r"^FROM\s+(\S+)", verifier_df, re.M)
    lake_from = re.findall(r"^FROM\s+(\S+)", lake_df, re.M)
    assert len(verifier_from) == 1 and len(lake_from) == 1
    assert lake_from[0] == verifier_from[0]
    assert "@sha256:" in lake_from[0]
    # Zero RUN instructions keep dual-arch buildx QEMU-free.
    assert not re.search(r"^RUN\s+", lake_df, re.M)
    assert "USER verifier" in lake_df
    assert 'ENTRYPOINT ["/usr/local/bin/pm-lake-merge-entrypoint"]' in lake_df


def test_lake_merge_compose_is_hardened_and_secret_free():
    raw = (ROOT / "deploy/lake-merge/compose.yml").read_text(encoding="utf-8")
    compose = yaml.load(raw, Loader=yaml.BaseLoader)
    svc = compose["services"]["lake-merge"]
    assert svc["read_only"] == "true"
    assert svc["init"] == "true"
    assert svc["cap_drop"] == ["ALL"]
    assert "no-new-privileges:true" in svc["security_opt"]
    assert "ghcr.io/proofmesh-org/proofmesh-lake-merge" in svc["image"]
    env = svc["environment"]
    for req in ("PM_MULTI_MERGE_HOST_URL", "PM_MULTI_MERGE_TOKEN", "PM_MULTI_MERGE_RECEIPT_KEY"):
        assert req in env and ":?" in env[req]
    # Ensure example env never ships real secrets.
    example = (ROOT / "deploy/lake-merge/.env.example").read_text(encoding="utf-8")
    assert "\nPM_MULTI_MERGE_TOKEN=\n" in example
    assert "\nPM_MULTI_MERGE_RECEIPT_KEY=\n" in example


def test_lake_merge_workflow_contract():
    wf = yaml.load(
        (ROOT / ".github/workflows/lake-merge-image.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )
    assert wf["permissions"] == {"contents": "read"}
    jobs = wf["jobs"]
    assert set(jobs) == {"build", "publish"}
    assert "permissions" not in jobs["build"]
    assert jobs["publish"]["permissions"] == {"contents": "read", "packages": "write"}
    arches = {item["arch"] for item in jobs["build"]["strategy"]["matrix"]["include"]}
    assert arches == {"amd64", "arm64"}
    pub_cond = str(jobs["publish"]["if"])
    assert "ProofMesh-org/ProofMesh" in pub_cond


@LINUX
def test_lake_merge_shell_scripts_syntax_and_entrypoint(tmp_path):
    entrypoint = ROOT / "deploy/lake-merge/entrypoint.sh"
    up_sh = ROOT / "deploy/lake-merge/up.sh"
    subprocess.run(["sh", "-n", str(entrypoint)], check=True)
    subprocess.run(["bash", "-n", str(up_sh)], check=True)

    # Exercise entrypoint argument assembly with a stub binary.
    stub_dir = tmp_path / "opt/proofmesh"
    stub_dir.mkdir(parents=True)
    patched = tmp_path / "entrypoint.sh"
    stub_bin = stub_dir / "pm-lake-merge"
    stub_bin.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\"\n", encoding="utf-8")
    stub_bin.chmod(0o755)
    lean_path_file = stub_dir / "lake-merge-lean-path"
    lean_path_file.write_text("/opt/mathlib:/opt/lean/lib/lean\n", encoding="utf-8")

    script_text = (
        entrypoint.read_text(encoding="utf-8")
        .replace("/opt/proofmesh/pm-lake-merge", str(stub_bin))
        .replace("/opt/proofmesh/lake-merge-lean-path", str(lean_path_file))
    )
    patched.write_text(script_text, encoding="utf-8")
    patched.chmod(0o755)

    # Passthrough flags work without credentials.
    res = subprocess.run([str(patched), "--help"], capture_output=True, text=True, check=True)
    assert res.stdout.strip() == "--help"

    # Daemon mode wires defaults and forwards trailing overrides last.
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "PM_MULTI_MERGE_HOST_URL": "http://127.0.0.1:18788",
        "PM_MULTI_MERGE_TOKEN": "a" * 64,
        "PM_MULTI_MERGE_RECEIPT_KEY": "b" * 64,
        "PM_MULTI_MERGE_JOBS": "2",
        "PM_MULTI_MERGE_WORKER_ID": "test-worker",
        "PM_MULTI_MERGE_TOOLCHAIN": "leanprover/lean4:v4.36.0",
        "PM_MULTI_MERGE_BASELINE_MANIFEST_SHA256": "0" * 64,
    }
    res = subprocess.run(
        [str(patched), "run-once", "--jobs", "4"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    argv = res.stdout.splitlines()
    assert argv[0] == "run-once"
    assert "--host-url" in argv and "http://127.0.0.1:18788" in argv
    assert "--lean-path" in argv and "/opt/mathlib:/opt/lean/lib/lean" in argv
    assert "--sandbox" in argv and "direct-unsafe" in argv
    assert "--poll-secs" not in argv
    # Trailing override appears after default --jobs 2.
    assert argv[-2:] == ["--jobs", "4"]

    if shutil.which("bash"):
        help_res = subprocess.run(
            ["bash", str(up_sh), "--help"], capture_output=True, text=True, check=True
        )
        assert "Usage: up.sh" in help_res.stdout
