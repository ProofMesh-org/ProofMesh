import json
import shutil
import subprocess
import sys
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts/participant_candidate.py"
PLAN = Path(__file__).resolve().parents[1] / "deploy/production/plan.py"
CURRENT_COMPOSE = "services:\n  verifier:\n    image: ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.4.0\n"
OLD_COMPOSE = "services:\n  verifier:\n    image: ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3.3.1\n"


def git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True, text=True).stdout.strip()


def repo(path):
    path.mkdir()
    git(path, "init", "-q", "-b", "dev")
    git(path, "config", "core.autocrlf", "false")
    git(path, "config", "user.name", "test")
    git(path, "config", "user.email", "test@example.invalid")


def commit(root, message):
    git(root, "add", ".")
    git(root, "commit", "-qm", message)
    return git(root, "rev-parse", "HEAD")


def engine_repo(path, invalid_verifier=False):
    repo(path)
    (path / "scripts").mkdir()
    shutil.copy2(SCRIPT, path / "scripts/participant_candidate.py")
    (path / "deploy/production").mkdir(parents=True)
    shutil.copy2(PLAN, path / "deploy/production/plan.py")
    (path / "deploy/production/release.json").write_text(json.dumps({"client": "c" * 40, "web": "d" * 40}) + "\n")
    (path / "deploy/verifier").mkdir(parents=True)
    (path / "deploy/verifier/compose.yml").write_text(OLD_COMPOSE, newline="\n")
    (path / "deploy/verifier/release-tag").write_text("participant-v3.3.1\n")
    (path / "deploy/verifier/Dockerfile").write_text("FROM scratch\n")
    (path / "deploy/verifier/participant-entrypoint.sh").write_text("#!/bin/sh\n")
    (path / "tests/cross_repo").mkdir(parents=True)
    (path / "tests/cross_repo/workbenches-v1.json").write_text(json.dumps({"verifier": {
        "repo": "ProofMesh-org/ProofMesh-Verifier",
        "commit": "bad" if invalid_verifier else "e" * 40,
    }}) + "\n")
    oldrev = commit(path, "old candidate inputs")
    (path / "deploy/verifier/compose.yml").write_text(CURRENT_COMPOSE, newline="\n")
    (path / "deploy/verifier/release-tag").write_text("participant-v3.4.0\n")
    revision = commit(path, "candidate inputs")
    git(path, "remote", "add", "origin", str(path))
    git(path, "update-ref", "refs/remotes/origin/dev", revision)
    return revision, oldrev


def client_repo(path, pin, compose=OLD_COMPOSE):
    repo(path)
    (path / "proofmesh_client/installers").mkdir(parents=True)
    (path / "proofmesh_client/installers/compose.yml").write_bytes(compose.rstrip("\n").encode())
    (path / "tests").mkdir()
    (path / "tests/participant-engine.sha").write_text(pin + "\n", newline="\n")
    commit(path, "client dev")
    git(path, "remote", "add", "origin", str(path))
    git(path, "update-ref", "refs/remotes/origin/dev", "HEAD")


def invoke(engine, client, revision, out):
    return subprocess.run(
        [sys.executable, str(engine / "scripts/participant_candidate.py"), "--client-root", str(client),
         "--engine-revision", revision, "--output-dir", str(out)], capture_output=True, text=True
    )


def test_candidate_patch_applies_and_repeat_is_noop(tmp_path):
    engine = tmp_path / "engine"
    revision, oldrev = engine_repo(engine)
    client = tmp_path / "client"
    client_repo(client, pin=oldrev)
    out = tmp_path / "out"
    result = invoke(engine, client, revision, out)
    assert result.returncode == 0, result.stderr
    patch = out / "participant-candidate.patch"
    assert patch.exists() and patch.stat().st_size
    git(client, "apply", str(patch))
    git(client, "add", ".")
    git(client, "commit", "-qm", "apply candidate")
    git(client, "update-ref", "refs/remotes/origin/dev", "HEAD")
    second = invoke(engine, client, revision, tmp_path / "second")
    assert second.returncode == 0, second.stderr
    assert "status=already-aligned" in second.stdout
    assert not (tmp_path / "second/participant-candidate.patch").exists()


def test_rejects_stale_engine_revision_and_engine_dev_inputs(tmp_path):
    engine = tmp_path / "engine"
    revision, oldrev = engine_repo(engine)
    client = tmp_path / "client"
    client_repo(client, pin=oldrev)
    result = invoke(engine, client, "0" * 40, tmp_path / "old-engine")
    assert result.returncode != 0 and "tested Engine HEAD" in result.stderr
    (engine / "deploy/verifier/release-tag").write_text("participant-v3.4.1\n")
    newer = commit(engine, "new participant input")
    git(engine, "update-ref", "refs/remotes/origin/dev", newer)
    git(engine, "checkout", "--detach", revision)
    result = invoke(engine, client, revision, tmp_path / "stale-dev")
    assert result.returncode != 0 and "Stale candidate" in result.stderr


def test_rejects_invalid_verifier_lock_and_client_pin(tmp_path):
    engine = tmp_path / "engine"
    revision, oldrev = engine_repo(engine, invalid_verifier=True)
    client = tmp_path / "client"
    client_repo(client, pin=oldrev)
    result = invoke(engine, client, revision, tmp_path / "bad-lock")
    assert result.returncode != 0 and "Invalid Verifier" in result.stderr

    engine2 = tmp_path / "engine2"
    revision2, _ = engine_repo(engine2)
    client2 = tmp_path / "client2"
    client_repo(client2, pin="bad")
    result = invoke(engine2, client2, revision2, tmp_path / "unknown-pin")
    assert result.returncode != 0 and "Invalid Client" in result.stderr


def test_verifier_only_then_client_backfill(tmp_path):
    engine, client = tmp_path / "engine", tmp_path / "client"
    revision, _ = engine_repo(engine)
    client_repo(client, pin=revision)
    template = client / "proofmesh_client/installers/compose.yml"
    template.write_bytes(CURRENT_COMPOSE.encode())
    commit(client, "unrelated Client PR with matching template")
    lock = engine / "tests/cross_repo/workbenches-v1.json"
    data = json.loads(lock.read_text())
    data["verifier"]["commit"] = "f" * 40
    lock.write_text(json.dumps(data))
    candidate = commit(engine, "update only the independent Verifier")
    git(engine, "update-ref", "refs/remotes/origin/dev", candidate)
    out = tmp_path / "out"
    result = invoke(engine, client, candidate, out)
    assert result.returncode == 0, result.stderr
    patch = out / "participant-candidate.patch"
    assert b"compose.yml" not in patch.read_bytes()
    git(client, "apply", str(patch))
    assert (client / "tests/participant-engine.sha").read_bytes() == (candidate + "\n").encode()
    reviewed = commit(client, "reviewed candidate")
    release = engine / "deploy/production/release.json"
    release.write_text(json.dumps({"client": reviewed, "web": "d" * 40}))
    backfill = commit(engine, "pin reviewed Client")
    git(engine, "update-ref", "refs/remotes/origin/dev", backfill)
    result = invoke(engine, client, backfill, out)
    assert result.returncode == 0, result.stderr
    assert not patch.exists()


def test_only_successful_dev_matrix_can_offer_a_patch():
    import yaml

    workflow = SCRIPT.parents[1] / ".github/workflows/participant-v3.yml"
    spec = yaml.load(workflow.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    job = spec["jobs"]["participant-candidate"]
    assert job["needs"] == ["test"]
    assert job["if"] == (
        "github.repository == 'ProofMesh-org/ProofMesh' && "
        "github.event_name == 'push' && github.ref == 'refs/heads/dev'"
    )
    assert job.get("permissions", spec["permissions"]) == {"contents": "read"}
    assert "secrets." not in str(job)
    assert "scripts/participant_candidate.py" in spec["on"]["push"]["paths"]
