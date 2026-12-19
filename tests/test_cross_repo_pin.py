"""Offline regression for #886 P0-A cross-repo pin & tamper detection.

Runs inside standard pytest without sibling checkouts, network, or PostgreSQL.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess

import pytest

ROOT = Path(__file__).resolve().parents[1]


def _load_e2e_module():
    spec = importlib.util.spec_from_file_location(
        "e2e_project_workbenches", ROOT / "scripts/e2e_project_workbenches.py"
    )
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_cross_repo_pin_matches_pm_fixtures_byte_for_byte():
    e2e = _load_e2e_module()
    pin = e2e.load_pin()

    b725 = pin["bench_725"]
    manifest_725_bytes = (ROOT / b725["pm_manifest_fixture"]).read_bytes()
    manifest_725 = e2e.verify_manifest_bytes(
        bench_key="parity-725",
        actual_bytes=manifest_725_bytes,
        expected_fixture_bytes=manifest_725_bytes,
        expected_sha256=b725["manifest_sha256"],
        expected_bench_id=b725["bench_id"],
        expected_version=b725["manifest_version"],
    )
    assert manifest_725["bench_id"] == "parity-725"

    blean = pin["bench_lean4"]
    manifest_lean_bytes = (ROOT / blean["pm_manifest_fixture"]).read_bytes()
    manifest_lean = e2e.verify_manifest_bytes(
        bench_key="lean4-proof",
        actual_bytes=manifest_lean_bytes,
        expected_fixture_bytes=manifest_lean_bytes,
        expected_sha256=blean["manifest_sha256"],
        expected_bench_id=blean["bench_id"],
        expected_version=blean["manifest_version"],
    )
    assert manifest_lean["bench_id"] == "lean4-proof"

    report_bytes = (ROOT / b725["pm_report_fixture"]).read_bytes()
    report = e2e.verify_report_excerpt(
        actual_bytes=report_bytes,
        expected_fixture_bytes=report_bytes,
        expected=b725["expected"],
    )
    assert report["rough_control_verdict"] == "negative_finding"
    assert report["proof_status"] == "numerical"


def test_cross_repo_tamper_checks_identify_exact_step():
    e2e = _load_e2e_module()
    pin = e2e.load_pin()
    b725 = pin["bench_725"]
    manifest_725_bytes = (ROOT / b725["pm_manifest_fixture"]).read_bytes()
    report_bytes = (ROOT / b725["pm_report_fixture"]).read_bytes()

    result = e2e.run_tamper_negative_checks(pin, manifest_725_bytes, report_bytes)
    assert result == {
        "manifest_1byte_tamper_detected_step": "manifest/parity-725",
        "report_1byte_tamper_detected_step": "report/parity-725",
    }

    bad_manifest = manifest_725_bytes.replace(b'"auto_accept_on_verify_pass": false', b'"auto_accept_on_verify_pass": true')
    with pytest.raises(e2e.CrossRepoMismatchError) as exc:
        e2e.verify_manifest_bytes(
            bench_key="parity-725",
            actual_bytes=bad_manifest,
            expected_fixture_bytes=bad_manifest,
            expected_sha256=e2e.sha256_bytes(bad_manifest),
            expected_bench_id="parity-725",
            expected_version="0.1.0",
        )
    assert exc.value.step == "manifest/parity-725"


def test_lean_draft_detects_changed_content_even_if_children_are_identical():
    e2e = _load_e2e_module()
    draft = b'{"children":[],"glue":"a"}\n'
    digest = e2e.sha256_bytes(draft)
    assert e2e.verify_lean_draft(draft, digest) == digest
    with pytest.raises(e2e.CrossRepoMismatchError) as exc:
        e2e.verify_lean_draft(draft.replace(b'"a"', b'"b"'), digest)
    assert exc.value.step == "draft/lean4-proof"


def test_pinned_checkout_rejects_local_changes(tmp_path):
    e2e = _load_e2e_module()

    def git(*args):
        return subprocess.check_output(["git", "-C", str(tmp_path), *args], text=True).strip()

    git("init", "-q")
    source = tmp_path / "source.rs"
    source.write_bytes(b"fn main() {}\n")
    git("add", "source.rs")
    git("-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
        "commit", "-qm", "fixture", "--no-gpg-sign")
    commit = git("rev-parse", "HEAD")
    assert e2e.verify_git_pin(tmp_path, commit, "sample", False) == commit

    extra = tmp_path / "build.rs"
    extra.write_bytes(b"fn main() {}\n")
    with pytest.raises(e2e.CrossRepoMismatchError, match="git-pin/sample"):
        e2e.verify_git_pin(tmp_path, commit, "sample", False)
    extra.unlink()
    source.write_bytes(b"fn main() { /* local */ }\n")
    with pytest.raises(e2e.CrossRepoMismatchError, match="git-pin/sample"):
        e2e.verify_git_pin(tmp_path, commit, "sample", False)
    git("add", "source.rs")
    with pytest.raises(e2e.CrossRepoMismatchError, match="git-pin/sample"):
        e2e.verify_git_pin(tmp_path, commit, "sample", False)
    assert e2e.verify_git_pin(tmp_path, commit, "sample", True) == commit
