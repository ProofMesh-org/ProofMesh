"""Unit and contract tests for scripts/release_prep.py and .github/workflows/release-prep.yml."""

from __future__ import annotations

import base64
import json
import re
import shutil
import subprocess
from pathlib import Path

import pytest
import yaml

from deploy.production import plan
from scripts import release_prep

ROOT = Path(__file__).resolve().parents[1]


def _seed_release_workspace(tmp_path: Path, *, with_git_tags: tuple[str, ...] = ()) -> Path:
    """Copy only the real release-managed files and workspace Cargo manifests into tmp_path."""
    rel_paths = list(release_prep.MANAGED_FILES) + list(release_prep.READONLY_PLAN_FILES) + [
        "deploy/production/plan.py",
    ]
    for member_toml in (ROOT / "rust").glob("*/*/Cargo.toml"):
        rel_paths.append(member_toml.relative_to(ROOT).as_posix())

    for rel in rel_paths:
        src = ROOT / rel
        dst = tmp_path / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)

    if with_git_tags:
        git = lambda *args: subprocess.check_call(
            ["git", "-c", "user.name=test", "-c", "user.email=test@example.invalid", *args],
            cwd=tmp_path,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        git("init", "-q")
        git("commit", "--allow-empty", "-qm", "seed")
        for tag in with_git_tags:
            git("tag", tag)
    return tmp_path


def test_bump_uses_max_of_workspace_and_latest_git_tag(tmp_path):
    """When dev pyproject.toml lags behind a main release tag, --bump advances past the tag."""
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v4.3.1", "v99.0.0", "verifier-image-v1-20261211.4"))
    current = plan.release_version(ws)
    res = release_prep.prepare_release(ws, bump="patch", dry_run=True)
    assert res.previous_version == current
    assert res.latest_tag == "99.0.0"
    assert res.target_version == "99.0.1"

    # Explicit version <= latest tag must be rejected immediately.
    with pytest.raises(ValueError, match="strictly greater than latest release tag v99.0.0"):
        release_prep.prepare_release(ws, version="99.0.0", dry_run=True)
    with pytest.raises(ValueError, match="strictly greater than latest release tag v99.0.0"):
        release_prep.prepare_release(ws, version="98.9.9", dry_run=True)


def test_dry_run_validates_with_plan_without_modifying_files(tmp_path):
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v99.0.0",))
    before = {rel: (ws / rel).read_bytes() for rel in release_prep.MANAGED_FILES}

    new_client = "a" * 40
    new_web = "b" * 40
    new_verifier = "c" * 40
    res = release_prep.prepare_release(
        ws,
        bump="minor",
        client_sha=new_client,
        web_sha=new_web,
        verifier_sha=new_verifier,
        participant_tag="participant-v3.99.0",
        dry_run=True,
    )

    assert res.dry_run is True
    assert res.target_version == "99.1.0"
    assert set(res.changed_components) == {"engine", "client", "web", "verifier", "participant_tag"}
    assert len(res.updated_files) == len(release_prep.MANAGED_FILES)
    # Zero workspace mutations in dry-run mode.
    for rel, raw in before.items():
        assert (ws / rel).read_bytes() == raw


def test_apply_syncs_all_managed_files_and_passes_plan_and_cargo_lock(tmp_path):
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v99.0.0",))
    dev_pin_before = plan.dev_client_pin(ws)
    new_client = "1" * 40
    new_web = "2" * 40
    new_verifier = "3" * 40
    new_tag = "participant-v3.99.1"

    res = release_prep.prepare_release(
        ws,
        version="99.0.1",
        recommended_client_version="99.0.0",
        client_sha=new_client,
        web_sha=new_web,
        verifier_sha=new_verifier,
        participant_tag=new_tag,
        dry_run=False,
    )

    assert res.dry_run is False
    assert plan.release_version(ws) == "99.0.1"
    resolved = plan.plan(ws)
    assert plan.dev_client_pin(ws) == dev_pin_before
    assert resolved == {
        "client": new_client,
        "web": new_web,
        "verifier": new_verifier,
        "image": f"ghcr.io/proofmesh-org/proofmesh-verifier:{new_tag}",
    }
    release_prep.check_cargo_lock(ws, "99.0.1")

    # Verify RECOMMENDED_CLIENT_VERSION and check_image_pull.py were updated and workbenches-v1.json kept LF endings.
    lib_rs = (ws / "rust/crates/pm-domain/src/lib.rs").read_text(encoding="utf-8")
    assert 'pub const HOST_VERSION: &str = "99.0.1";' in lib_rs
    assert 'pub const RECOMMENDED_CLIENT_VERSION: &str = "99.0.0";' in lib_rs
    check_pull = (ws / "scripts/check_image_pull.py").read_text(encoding="utf-8")
    assert f'DEFAULT_IMAGE = "ghcr.io/proofmesh-org/proofmesh-verifier:{new_tag}"' in check_pull
    assert b"\r\n" not in (ws / "tests/cross_repo/workbenches-v1.json").read_bytes()

    # Third-party crate versions in Cargo.lock must not be corrupted.
    lock_text = (ws / "rust/Cargo.lock").read_text(encoding="utf-8")
    assert 'source = "registry+https://github.com/rust-lang/crates.io-index"' in lock_text


def test_cargo_lock_drift_is_detected(tmp_path):
    ws = _seed_release_workspace(tmp_path)
    current = plan.release_version(ws)
    release_prep.check_cargo_lock(ws, current)
    lock_path = ws / "rust/Cargo.lock"
    corrupted = lock_path.read_text(encoding="utf-8").replace(
        f'name = "pm-host"\nversion = "{current}"',
        'name = "pm-host"\nversion = "0.0.1"',
        1,
    )
    lock_path.write_text(corrupted, encoding="utf-8")
    with pytest.raises(ValueError, match="pm-host=0.0.1"):
        release_prep.check_cargo_lock(ws, current)


def test_network_sync_ancestry_and_compose_parity_guards(tmp_path):
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v4.4.0",))
    new_client = "4" * 40
    new_web = "5" * 40
    new_verifier = "6" * 40
    new_tag = "participant-v3.99.0"
    compose_raw = release_prep._update_compose_text(
        (ws / "deploy/verifier/compose.yml").read_text(encoding="utf-8"),
        new_tag,
    ).encode("utf-8")

    def fake_gh(endpoint: str):
        if endpoint == "repos/ProofMesh-org/proofmesh-client/commits/main":
            return {"sha": new_client}
        if endpoint == "repos/ProofMesh-org/proofmesh-web/commits/main":
            return {"sha": new_web}
        if endpoint == "repos/ProofMesh-org/ProofMesh-Verifier/commits/main":
            return {"sha": new_verifier}
        if "/compare/main..." in endpoint:
            return {"status": "identical"}
        if "installers/compose.yml" in endpoint:
            return {"content": base64.b64encode(compose_raw).decode("ascii")}
        raise AssertionError(f"unexpected endpoint: {endpoint}")

    # Changing verifier pin without bumping participant-tag must fail closed.
    with pytest.raises(ValueError, match="Bump --participant-tag"):
        release_prep.prepare_release(
            ws,
            bump="patch",
            sync_client=True,
            sync_web=True,
            sync_verifier=True,
            verify_ancestry=True,
            check_compose_parity=True,
            dry_run=True,
            gh_api=fake_gh,
        )

    res = release_prep.prepare_release(
        ws,
        bump="patch",
        sync_client=True,
        sync_web=True,
        sync_verifier=True,
        participant_tag=new_tag,
        verify_ancestry=True,
        check_compose_parity=True,
        dry_run=True,
        gh_api=fake_gh,
    )
    assert res.target.client == new_client
    assert res.target.web == new_web
    assert res.target.verifier == new_verifier
    assert res.target.participant_tag == new_tag
    assert res.ancestry_verified is True
    assert res.compose_parity_verified is True

    # Changing participant tag without matching proofmesh-client compose.yml must fail closed.
    with pytest.raises(ValueError, match="deploy/verifier/compose.yml differs"):
        release_prep.prepare_release(
            ws,
            bump="patch",
            participant_tag="participant-v3.9.0",
            check_compose_parity=True,
            dry_run=True,
            gh_api=fake_gh,
        )

    # Non-main-ancestor commit must fail closed.
    def diverged_gh(endpoint: str):
        if "/compare/main..." in endpoint:
            return {"status": "diverged"}
        return fake_gh(endpoint)

    with pytest.raises(ValueError, match="not an ancestor of main"):
        release_prep.prepare_release(
            ws,
            bump="patch",
            verify_ancestry=True,
            dry_run=True,
            gh_api=diverged_gh,
        )


def test_summary_markdown_tailors_verifier_and_image_checklists(tmp_path):
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v4.4.0",))
    no_change = release_prep.prepare_release(ws, bump="patch", dry_run=True)
    md_same = release_prep.render_summary_markdown(no_change)
    assert "Independent Verifier Server unchanged" in md_same
    assert "Participant v3 image tag unchanged" in md_same

    with_change = release_prep.prepare_release(
        ws,
        bump="minor",
        verifier_sha="7" * 40,
        participant_tag="participant-v3.6.0",
        dry_run=True,
    )
    md_diff = release_prep.render_summary_markdown(with_change)
    assert "Independent Verifier Server CHANGED" in md_diff
    assert "gh workflow run deploy-production.yml -R ProofMesh-org/ProofMesh-Verifier --ref main" in md_diff
    assert "Participant v3 image tag CHANGED" in md_diff
    assert 'gh workflow run participant-v3.yml -R ProofMesh-org/ProofMesh --ref main -f version_tag="participant-v3.6.0"' in md_diff


def test_release_prep_workflow_security_and_contract():
    wf_path = ROOT / ".github/workflows/release-prep.yml"
    wf = yaml.load(wf_path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    assert set(wf["on"].keys()) == {"workflow_dispatch"}
    assert wf["on"]["workflow_dispatch"]["inputs"]["dry_run"]["default"] == "true"
    assert wf["permissions"] == {"contents": "read"}

    job = wf["jobs"]["prepare"]
    assert job["permissions"] == {"contents": "write", "pull-requests": "write"}

    # Every external action must be pinned to a full 40-char commit SHA.
    for step in job["steps"]:
        uses = step.get("uses")
        if uses:
            assert re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}", uses), uses
        if uses and uses.startswith("actions/checkout@"):
            assert step["with"]["fetch-depth"] == "0"
            assert step["with"]["persist-credentials"] == "false"

    # Must enforce dev base branch before preparing a release PR.
    assert any("refs/heads/dev" in step.get("run", "") for step in job["steps"])


def test_cli_main_check_only_and_json_summary_outputs(tmp_path):
    ws = _seed_release_workspace(tmp_path, with_git_tags=("v99.0.0",))
    assert release_prep.main(["--root", str(ws), "--check-only"]) == 0

    summary_path = tmp_path / "out/summary.md"
    json_path = tmp_path / "out/result.json"
    rc = release_prep.main([
        "--root", str(ws),
        "--bump", "patch",
        "--dry-run",
        "--summary-out", str(summary_path),
        "--json-out", str(json_path),
    ])
    assert rc == 0
    payload = json.loads(json_path.read_text(encoding="utf-8"))
    assert payload["target_version"] == "99.0.1"
    assert payload["dry_run"] is True
    assert "ProofMesh Release v99.0.1" in summary_path.read_text(encoding="utf-8")


def test_default_gh_api_retries_transient_failure(monkeypatch):
    calls = {"n": 0}

    def flaky_check_output(cmd, *, text, stderr):
        calls["n"] += 1
        if calls["n"] == 1:
            raise subprocess.CalledProcessError(1, cmd, stderr="unexpected EOF")
        return '{"sha": "' + ("a" * 40) + '"}'

    monkeypatch.setattr(release_prep.subprocess, "check_output", flaky_check_output)
    monkeypatch.setattr(release_prep.time, "sleep", lambda _: None)
    data = release_prep.default_gh_api("repos/ProofMesh-org/proofmesh-web/commits/main")
    assert data["sha"] == "a" * 40
    assert calls["n"] == 2

