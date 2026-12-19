"""Offline regression for #886 P0-A cross-repo pin & tamper detection.

Runs inside standard pytest without sibling checkouts, network, or PostgreSQL.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path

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

    assert pin["stage"] == "P0-E"
    for key in ("bench_725", "bench_lean4", "verifier"):
        commit = pin[key]["commit"]
        assert len(commit) == 40 and all(c in "0123456789abcdef" for c in commit), f"invalid {key} commit: {commit}"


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
