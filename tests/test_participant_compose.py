import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

import pytest

import yaml


def test_participant_compose_matches_worker():
    root = Path(__file__).resolve().parents[1]
    service = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())["services"]["verifier"]
    assert service["command"] == ["--service"]
    assert service["cap_drop"] == ["ALL"]
    assert service["security_opt"] == ["no-new-privileges:true"]
    assert service["environment"]["PM_VERIFY_URL"].startswith("${PM_VERIFY_URL:?")
    assert service["environment"]["PM_VERIFY_WORKER_TOKEN"].startswith("${PM_VERIFY_WORKER_TOKEN:?")
    assert service["environment"]["PM_VERIFY_WORKER_ID"].startswith("${PM_VERIFY_WORKER_ID:?")
    assert "PROOFMESH_TOKEN" not in service["environment"]
    assert "PROOFMESH_URL" not in service["environment"]
    probe = service["healthcheck"]["test"]
    assert probe == ["CMD", "/opt/proofmesh/pm-worker", "--healthcheck"]
    assert "python" not in " ".join(probe).lower() and "TOKEN" not in " ".join(probe)


@pytest.mark.skipif(sys.platform != "linux", reason="Linux participant image")
def test_participant_entrypoint_disables_core_dumps():
    root = Path(__file__).resolve().parents[1]
    script = (root / "deploy/verifier/participant-entrypoint.sh").read_text()
    # Replace only the worker executable. Check the limits inherited across exec.
    probe = script.replace("/opt/proofmesh/pm-worker", '"$TEST_WORKER"')
    env = dict(os.environ, TEST_WORKER=sys.executable, PM_VERIFY_LEAN_TOOLCHAIN="test",
               PM_VERIFY_LAKE_MANIFEST_SHA256="test", PM_VERIFY_PROJECT_REVISION="test")
    result = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c",
         "import resource; print(resource.getrlimit(resource.RLIMIT_CORE))"],
        env=env, check=True, capture_output=True, text=True,
    )
    assert result.stdout.strip() == "(0, 0)"

    # When PM_VERIFY_PLANS is set (volunteer draft mode), PM_VERIFY_LEAN_* must not be exported.
    plans_env = {k: v for k, v in os.environ.items() if not k.startswith("PM_VERIFY_LEAN_")}
    plans_env.update(TEST_WORKER=sys.executable, PM_VERIFY_PLANS="/tmp/plans")
    plans_res = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c",
         "import os; print([k for k in os.environ if k.startswith('PM_VERIFY_LEAN_')])"],
        env=plans_env, check=True, capture_output=True, text=True,
    )
    assert plans_res.stdout.strip() == "[]"


def test_participant_publish_channel_and_permissions():
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)
    assert workflow["on"]["workflow_dispatch"]["inputs"]["version_tag"]["required"] == "true"
    assert workflow["permissions"] == {"contents": "read"}
    client = next(step for step in workflow["jobs"]["test"]["steps"]
                  if step.get("with", {}).get("repository") == "ProofMesh-org/proofmesh-client")
    pins = json.loads((root / "deploy/production/release.json").read_text())
    assert client["with"]["ref"] == pins["client"]
    assert client["with"]["persist-credentials"] == "false"
    publish = workflow["jobs"]["publish"]
    assert publish["needs"] == ["test", "release-request"]
    assert publish["if"] == "needs.release-request.outputs.tag != ''"
    request = workflow["jobs"]["release-request"]
    assert "github.event.repository.default_branch == 'main'" in request["if"]
    assert "github.event_name == 'push' && github.ref == 'refs/heads/dev'" in request["if"]
    assert "vars.ENABLE_PARTICIPANT_V3_DEV == 'true'" in request["if"]
    installer = workflow["jobs"]["dev-installer"]
    assert installer["needs"] == "publish"
    assert installer["if"] == (
        "github.event_name == 'push' && github.ref == 'refs/heads/dev' && "
        "vars.ENABLE_PARTICIPANT_V3_DEV == 'true'"
    )
    assert installer["permissions"] == {"contents": "write"}
    assert publish["permissions"] == {"contents": "read", "packages": "write"}
    tag = (root / "deploy/verifier/release-tag").read_text().strip()
    compose = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())
    assert compose["services"]["verifier"]["image"] == f"ghcr.io/proofmesh-org/proofmesh-verifier:{tag}"
    steps = publish["steps"]
    check = next(i for i, step in enumerate(steps) if "REQUESTED_TAG" in step.get("env", {}))
    login = next(i for i, step in enumerate(steps) if step.get("uses", "").startswith("docker/login-action"))
    assert check < login
    assert '[[ "$image" == "ghcr.io/proofmesh-org/proofmesh-verifier:$REQUESTED_TAG" ]]' in steps[check]["run"]


@pytest.mark.skipif(sys.platform == "win32", reason="GitHub Actions Linux shell")
def test_dev_and_main_cannot_publish_each_others_image(tmp_path):
    root = Path(__file__).resolve().parents[1]
    jobs = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)["jobs"]
    check = next(step for step in jobs["publish"]["steps"] if "REQUESTED_TAG" in step.get("env", {}))
    revision = "a1" * 20
    stable = (root / "deploy/verifier/release-tag").read_text().strip()
    dev = f"participant-v3-dev-{revision}"
    compose = tmp_path / "deploy/verifier/compose.yml"
    compose.parent.mkdir(parents=True)
    compose.write_bytes((root / "deploy/verifier/compose.yml").read_bytes())
    output = tmp_path / "output"
    env = dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_SHA=revision,
               GITHUB_ENV=str(output), GITHUB_OUTPUT=str(output), GITHUB_REF="refs/heads/dev")
    request = jobs["release-request"]["steps"][-1]["run"]
    subprocess.run(["bash", "-c", request], cwd=tmp_path, env=env, check=True)
    assert output.read_text().strip() == f"tag={dev}"
    for branch, tag, allowed in [("dev", dev, True), ("main", stable, True), ("dev", stable, False),
                                 ("main", dev, False), ("dev", dev[:-1] + "0", False)]:
        output.write_text("")
        env.update(GITHUB_REF=f"refs/heads/{branch}", REQUESTED_TAG=tag)
        result = subprocess.run(["bash", "-c", check["run"]], cwd=tmp_path, env=env)
        assert (result.returncode == 0) == allowed
        expected = f"IMAGE=ghcr.io/proofmesh-org/proofmesh-verifier:{tag}" if allowed else ""
        assert output.read_text().strip() == expected


@pytest.mark.skipif(sys.platform != "linux", reason="GitHub Actions Linux shell and jq")
def test_dev_installer_migration_and_replays(tmp_path):
    root = Path(__file__).resolve().parents[1]
    jobs = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)["jobs"]
    script = next(s["run"] for s in jobs["dev-installer"]["steps"] if "git commit-tree" in s.get("run", ""))
    origin = tmp_path / "origin.git"
    repo = tmp_path / "checkout"
    dist = repo / "dist"
    dist.mkdir(parents=True)
    env = dict(PATH=os.environ["PATH"], HOME=str(tmp_path), GIT_ALLOW_PROTOCOL="file",
               GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/dev")

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True).strip()

    def bundle(sha):
        (dist / "client-bundle.json").write_text(json.dumps(dict(channel="dev", engine_commit=sha)))

    git("init", "-q", "--bare", str(origin))
    git("init", "-q", "-b", "dev")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.invalid")
    git("remote", "add", "origin", str(origin))
    git("commit", "--allow-empty", "-qm", "dev base")
    base = git("rev-parse", "HEAD")
    old_engine = "a0" * 20  # Only the old manifest survived the dev reset.
    bundle(old_engine)
    git("add", "dist")
    tree = git("write-tree", "--prefix=dist/")
    git("reset", "-q", "--", "dist")
    unknown = git("commit-tree", tree, "-m", "same manifest, unreviewed tip")
    legacy = git("commit-tree", tree, "-p", unknown, "-m", "reviewed tip")
    git("commit", "--allow-empty", "-qm", "recovery")
    recovery = git("rev-parse", "HEAD")
    git("push", "-q", "origin", "dev", f"{unknown}:refs/heads/v3-dev-dist")
    script = (script.replace("56fa7fc30e3d85dcf459dc71abc279d185687e46", legacy)
              .replace("6472db866303480bc4a30059ada8511e31413338", old_engine)
              .replace("ed8f2fda0f5f2401f415e423f6d9797d662c10dd", base))

    def publish(sha, allowed):
        bundle(sha)
        with tempfile.TemporaryDirectory(dir=tmp_path) as runner:
            result = subprocess.run(["bash", "-c", script], cwd=repo,
                                    env=dict(env, GITHUB_SHA=sha, RUNNER_TEMP=runner))
        assert (result.returncode == 0) == allowed
        assert git("--git-dir", str(origin), "rev-parse", "dev") == git("rev-parse", "dev")
        return git("--git-dir", str(origin), "rev-parse", "v3-dev-dist")

    assert publish(recovery, False) == unknown
    git("push", "-q", "origin", f"{legacy}:refs/heads/v3-dev-dist")
    assert publish(base, False) == legacy
    migrated = publish(recovery, True)
    assert git("rev-parse", f"{migrated}^") == legacy
    assert json.loads(git("show", f"{migrated}:client-bundle.json"))["engine_commit"] == recovery

    git("commit", "--allow-empty", "-qm", "new engine")
    git("push", "-q", "origin", "dev")
    latest = git("rev-parse", "HEAD")
    updated = publish(latest, True)
    assert git("rev-parse", f"{updated}^") == migrated
    assert publish(recovery, False) == updated
    assert publish(latest, True) == updated
    (dist / "client.pyz").write_bytes(b"changed artifact")
    assert publish(latest, False) == updated
