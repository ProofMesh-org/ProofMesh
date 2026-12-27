"""Offline regression for #886 P0-A cross-repo pin & tamper detection.

Runs inside standard pytest without sibling checkouts, network, or PostgreSQL.
"""

from __future__ import annotations

import importlib.util
import json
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


def test_lean_draft_only_masks_the_verified_delivery_id():
    e2e = _load_e2e_module()
    template = '{"children":[],"glue":"a","source":{"delivery_id":"00000000-0000-0000-0000-000000000000"}}\n'
    expected = e2e.sha256_bytes(template.encode())
    source_id = "06641096-c668-4133-86e1-6d5d5af62cd2"
    draft = template.replace("00000000-0000-0000-0000-000000000000", source_id)
    digest = e2e.sha256_bytes(draft.encode())
    assert digest != expected
    assert e2e.verify_lean_draft(draft, digest, source_id, expected) == expected
    for changed in (draft.replace('"a"', '"b"'), draft.rstrip(), draft.replace(source_id, "wrong")):
        with pytest.raises(e2e.CrossRepoMismatchError) as exc:
            e2e.verify_lean_draft(changed, e2e.sha256_bytes(changed.encode()), source_id, expected)
        assert exc.value.step == "draft/lean4-proof"
    with pytest.raises(e2e.CrossRepoMismatchError, match="content digest"):
        e2e.verify_lean_draft(draft, expected, source_id, expected)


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


def test_single_effect_check_rejects_duplicate_submission():
    e2e = _load_e2e_module()
    work = {"work_id": "probe", "events": [{"event_kind": "delivery.submitted"}]}
    e2e.check_events(work, ["delivery.submitted"])
    work["events"] *= 2
    with pytest.raises(e2e.CrossRepoMismatchError) as exc:
        e2e.check_events(work, ["delivery.submitted"])
    assert exc.value.step == "events/probe"


def test_bench_process_is_not_given_test_db_settings(monkeypatch):
    e2e = _load_e2e_module()
    for key in ("PGDATABASE", "PGHOST", "DATABASE_URL", "PROOFMESH_DATABASE_URL", "PM_SHADOW_TOKEN"):
        monkeypatch.setenv(key, "synthetic")
        assert key not in e2e.bench_env()


def _summary():
    return {
        "stage": "P0-E",
        "pins": {
            "pm_checkout": "a" * 40,
            "bench_725": "b" * 40,
            "bench_lean4": "c" * 40,
            "verifier": "d" * 40,
            "require_clean_benches": True,
        },
        "theorem": {
            "lean4_draft_sha256": "1" * 64,
            "lean4_draft_template_sha256": "2" * 64,
            "lean4_leaf_draft_sha256": "3" * 64,
            "lean4_leaf_template_sha256": "4" * 64,
            "source_evidence_level": "numerical",
        },
        "verifier": {"offline_examples_verified": True},
        "checks": {"unique_event_history": True, "lean_pause_and_resume": True},
    }


@pytest.mark.parametrize("result", [False, None, 1])
def test_two_runs_cannot_both_omit_or_skip_lean_pause(result):
    e2e = _load_e2e_module()
    first, second = _summary(), _summary()
    for summary in (first, second):
        if result is None:
            del summary["checks"]["lean_pause_and_resume"]
        else:
            summary["checks"]["lean_pause_and_resume"] = result
    with pytest.raises(e2e.CrossRepoMismatchError, match="repeat/checks"):
        e2e.check_repeat(first, second)


def test_compare_clean_runs_saves_both_raw_digests_even_on_drift(tmp_path, monkeypatch):
    e2e = _load_e2e_module()
    first, second = _summary(), _summary()
    second["theorem"].update(lean4_draft_sha256="5" * 64, lean4_leaf_draft_sha256="6" * 64)
    baseline, result = tmp_path / "a.json", tmp_path / "b.json"
    baseline.write_text(json.dumps(first), encoding="utf-8")
    monkeypatch.setattr(e2e, "run_e2e", lambda args: second)
    args = [
        "--host", ".", "--bench-725", ".", "--bench-lean4", ".", "--verifier", ".",
        "--compare-with", str(baseline), "--output-json", str(result),
    ]
    assert e2e.main(args) == 0
    assert json.loads(result.read_text(encoding="utf-8")) == second
    assert second["theorem"]["lean4_draft_sha256"] == "5" * 64
    assert second["theorem"]["lean4_leaf_draft_sha256"] == "6" * 64
    second["checks"]["new"] = None
    with pytest.raises(e2e.CrossRepoMismatchError, match="repeat/checks"):
        e2e.main(args)
    assert json.loads(result.read_text(encoding="utf-8")) == second
    assert json.loads(baseline.read_text(encoding="utf-8")) == first


@pytest.mark.parametrize(
    "section, key, value",
    [
        ("theorem", "lean4_draft_template_sha256", "7" * 64),
        ("theorem", "lean4_leaf_template_sha256", "8" * 64),
        ("theorem", "lean4_leaf_draft_sha256", "bad"),
        ("theorem", "source_evidence_level", "other"),
        ("checks", "unique_event_history", 1),
        ("pins", "bench_725", "e" * 40),
        ("pins", "require_clean_benches", False),
        ("pins", "verifier", None),
        ("verifier", "offline_examples_verified", False),
    ],
)
def test_clean_runs_reject_changed_or_invalid_fields(section, key, value):
    e2e = _load_e2e_module()
    changed = _summary()
    changed[section][key] = value
    with pytest.raises(e2e.CrossRepoMismatchError, match="repeat/" + section):
        e2e.check_repeat(_summary(), changed)
    del changed[section][key]
    with pytest.raises(e2e.CrossRepoMismatchError, match="repeat/" + section):
        e2e.check_repeat(changed, _summary())


def test_repeat_requires_clean_verifier_and_distinct_outputs(tmp_path, monkeypatch):
    e2e = _load_e2e_module()
    prior = tmp_path / "input.json"
    prior.write_text(json.dumps(_summary()), encoding="utf-8")
    args = ["--host", ".", "--bench-725", ".", "--bench-lean4", ".", "--compare-with", str(prior)]
    monkeypatch.setattr(e2e, "run_e2e", lambda args: pytest.fail("must reject before running"))
    for extra in ([], ["--verifier", ".", "--allow-unpinned"], ["--verifier", ".", "--output-json", str(prior)]):
        with pytest.raises(SystemExit) as exc:
            e2e.main(args + extra)
        assert exc.value.code == 2
    assert json.loads(prior.read_text(encoding="utf-8")) == _summary()


@pytest.fixture
def lanes(monkeypatch):
    # Drive the real deadline without sleeping or starting external services.
    from types import SimpleNamespace

    monkeypatch.syspath_prepend(str(ROOT / "scripts"))
    spec = importlib.util.spec_from_file_location("e2e_verifier_lanes", ROOT / "scripts/e2e_verifier_lanes.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    ticks = iter(range(100))
    module.time = SimpleNamespace(monotonic=lambda: next(ticks), sleep=lambda _: None)
    return module


def _pool_sample(lanes):
    return {
        "workers": [
            {"worker_id": "demo-" + lane, "status": "ONLINE", "trusted": True, "effective_kinds": [lane]}
            for lane in lanes.LANES
        ],
        "capacity": {lane: {"workers": 1, "free_slots": 1} for lane in lanes.LANES},
    }


def test_verifier_pool_needs_roster_and_capacity_in_one_sample(lanes):
    busy, offline, wrong_kind, ready = [_pool_sample(lanes) for _ in range(4)]
    busy["capacity"]["L2"]["free_slots"] = 0
    offline["workers"][0]["status"] = "OFFLINE"
    wrong_kind["workers"][-1]["effective_kinds"] = ["L1"]
    ready["workers"][0]["effective_kinds"] = ["L1", "L1_MATHLIB"]
    pending = [busy, offline, wrong_kind, ready]
    lanes.wait_for_pool(lambda: pending.pop(0), check_capacity=True)
    assert not pending


@pytest.mark.parametrize("workers,free", [(1, 0), (2, 1), (1, 2)])
def test_verifier_pool_rejects_persistent_capacity_mismatch(lanes, workers, free):
    sample = _pool_sample(lanes)
    sample["capacity"]["CERTIFICATE"] = {"workers": workers, "free_slots": free}
    with pytest.raises(AssertionError, match="timeout.*CERTIFICATE") as error:
        lanes.wait_for_pool(lambda: sample, check_capacity=True)
    assert str((workers, free)) in str(error.value)


def test_verifier_pool_can_check_only_the_trusted_roster(lanes):
    sample = _pool_sample(lanes)
    del sample["capacity"]
    lanes.wait_for_pool(lambda: sample, check_capacity=False)
    sample["workers"][0]["trusted"] = False
    with pytest.raises(AssertionError, match="timeout.*L1"):
        lanes.wait_for_pool(lambda: sample, check_capacity=False)
