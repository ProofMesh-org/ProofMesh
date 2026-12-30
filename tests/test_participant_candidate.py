"""Exercise the same read-only patch entry point as the release workflow."""
import json
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

from scripts import release_prep

ROOT = Path(__file__).resolve().parents[1]
CI = ".github/workflows/ci.yml"
TEMPLATE = "proofmesh_client/installers/compose.yml"
BOM = "deploy/production/release.json"
LOCK = "tests/cross_repo/workbenches-v1.json"
COMPOSE = "deploy/verifier/compose.yml"
TAG = "deploy/verifier/release-tag"
SCRIPT = "scripts/participant_candidate.py"


def git(root, *args):
    return subprocess.check_output(["git", "-C", root, *args], text=True).strip()


def commit(root):
    git(root, "add", "-A")
    git(root, "commit", "-qm", "fixture")
    return git(root, "rev-parse", "HEAD")


def update(root, name, **fields):
    path = root / name
    data = json.loads(path.read_text(encoding="utf-8"))
    path.write_text(json.dumps(data | fields), encoding="utf-8")


@pytest.fixture
def repos(tmp_path):
    engine, client = tmp_path / "engine", tmp_path / "client"
    for path in (engine, client):
        path.mkdir()
        git(path, "init", "-q")
        git(path, "config", "core.autocrlf", "false")
        git(path, "config", "user.name", "fixture")
        git(path, "config", "user.email", "fixture@example.invalid")
    for name in [SCRIPT, "deploy/production/plan.py", BOM, LOCK, COMPOSE, TAG,
                 "deploy/verifier/Dockerfile", "deploy/verifier/participant-entrypoint.sh",
                 ".github/workflows/participant-v3.yml", ".github/workflows/participant-image.yml",
                 ".github/workflows/workbench-cross-repo.yml"]:
        (engine / name).parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(ROOT / name, engine / name)
    verifier = json.loads((engine / BOM).read_text())["verifier"]
    revision = commit(engine)
    (client / TEMPLATE).parent.mkdir(parents=True)
    shutil.copyfile(engine / COMPOSE, client / TEMPLATE)
    (client / CI).parent.mkdir(parents=True)
    (client / CI).write_text(f"""jobs:
  engine-smoke:
    steps:
      - uses: actions/checkout@v7
        with:
          repository: ProofMesh-org/ProofMesh
          ref: {revision}
  participant-smoke:
    steps:
      - uses: actions/checkout@v7
        with:
          repository: ProofMesh-org/ProofMesh
          # Candidate only
          ref: {revision}
      - uses: actions/checkout@v7
        with:
          repository: ProofMesh-org/ProofMesh-Verifier
          ref: {verifier}
""", newline="\n")
    commit(client)
    return engine, client


def run(repos, revision=None, *, error=None):
    engine, client = repos
    out = engine.parent / "output"
    proc = subprocess.run([sys.executable, str(engine / SCRIPT), "--client-root", str(client),
                           "--engine-revision", revision or git(engine, "rev-parse", "HEAD"),
                           "--output-dir", str(out)], capture_output=True, text=True)
    if error:
        assert proc.returncode and error in proc.stderr, proc.stderr
    else:
        assert proc.returncode == 0, proc.stderr
    return out / "participant-candidate.patch"


def test_upgrade_and_backfill(repos):
    engine, client = repos
    old = git(engine, "rev-parse", "HEAD")
    (client / TEMPLATE).write_bytes((client / TEMPLATE).read_bytes().rstrip())
    commit(client)
    tag = (engine / TAG).read_bytes().strip()
    (engine / TAG).write_bytes(b"participant-v3.999.1\n")
    (engine / COMPOSE).write_bytes((engine / COMPOSE).read_bytes().replace(tag, b"participant-v3.999.1"))
    new = commit(engine)
    run(repos, old, error="Engine HEAD")
    patch = run(repos)
    original = patch.read_bytes()
    assert run(repos).read_bytes() == original
    git(client, "apply", "--check", str(patch))
    git(client, "apply", str(patch))
    assert (client / TEMPLATE).read_bytes() == (engine / COMPOSE).read_bytes()
    ci = (client / CI).read_text()
    assert old in ci.split("  participant-smoke:")[0] and new in ci.split("  participant-smoke:")[1]
    reviewed = commit(client)
    assert not run(repos).exists()
    update(engine, BOM, client=reviewed)
    commit(engine)
    run(repos, error="stable client ref != release.json client")
    workflow = engine / ".github/workflows/participant-v3.yml"
    workflow.write_text(
        release_prep._update_participant_workflow_text(workflow.read_text(encoding="utf-8"), reviewed),
        encoding="utf-8", newline="\n",
    )
    commit(engine)
    assert not run(repos).exists()
    git(engine, "checkout", "--detach", old)
    run(repos, error="downgrade")


def test_verifier_and_project_inputs(repos):
    engine, client = repos
    new = "f" * 40
    update(engine, LOCK, verifier={"repo": "ProofMesh-org/ProofMesh-Verifier", "commit": new})
    commit(engine)
    run(repos, error="Invalid Verifier")
    update(engine, BOM, verifier=new)
    revision = commit(engine)
    patch = run(repos)
    assert b"compose.yml" not in patch.read_bytes()
    git(client, "apply", str(patch))
    ci = (client / CI).read_text()
    assert new in ci and revision in ci
    commit(client)
    baseline = json.loads((engine / BOM).read_text())["goldbach_baseline"]
    update(engine, BOM, goldbach_baseline=baseline | {"commit": "e" * 40})
    commit(engine)
    assert run(repos).exists()


def test_legacy_bom_only_allowed_as_previous_pin(repos):
    engine, client = repos
    current = git(engine, "rev-parse", "HEAD")
    path = engine / BOM
    original = path.read_bytes()
    path.write_text(json.dumps({"client": "a" * 40, "web": "b" * 40}))
    old = commit(engine)
    run(repos, error="Invalid Verifier")
    ci = client / CI
    ci.write_text(ci.read_text().replace(current, old), newline="\n")
    commit(client)
    path.write_bytes(original)
    candidate = commit(engine)
    git(client, "apply", str(run(repos)))
    assert candidate in ci.read_text() and old in ci.read_text().split("  participant-smoke:")[0]


def test_invalid_checkout_and_untrusted_verifier(repos):
    engine, client = repos
    path = client / CI
    path.write_text(path.read_text().replace(git(engine, "rev-parse", "HEAD"), "dev"), newline="\n")
    commit(client)
    run(repos, error="Invalid Client")
    update(engine, LOCK, verifier={"repo": "other/repo", "commit": "a" * 40})
    commit(engine)
    run(repos, error="Invalid Verifier")


def test_workflow_is_release_candidate_only_and_read_only():
    path = ROOT / ".github/workflows/participant-candidate.yml"
    spec = yaml.load(path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    assert spec["on"] == {"push": {"branches": ["release/v*"]}}
    assert spec["permissions"] == {"contents": "read"}
    job = spec["jobs"]["participant-candidate"]
    assert "permissions" not in job and "secrets." not in str(job)
    assert spec["concurrency"]["cancel-in-progress"] == "true"
    assert "refs/remotes/origin/$GITHUB_REF_NAME" in str(job)
    snapshot = job["steps"][1]["run"]
    assert "refs/heads/main" in snapshot and "^[0-9a-f]{40}$" in snapshot
    assert 'fetch --no-tags --depth=1 "$repo" "$base"' in snapshot
