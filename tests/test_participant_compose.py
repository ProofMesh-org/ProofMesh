import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

import yaml


def test_participant_compose_matches_worker():
    root = Path(__file__).resolve().parents[1]
    service = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())["services"]["verifier"]
    assert service["command"] == ["--sandbox-external", "--no-only-own"]
    assert service["cap_drop"] == ["ALL"]
    assert service["environment"]["PROOFMESH_TOKEN"].startswith("${PROOFMESH_TOKEN:?")
    assert service["environment"]["PROOFMESH_CONTAINER_READINESS"] == "1"
    probe = service["healthcheck"]["test"][-1]
    assert "/tmp/proofmesh-heartbeat" in probe and "TOKEN" not in probe
    assert "/tmp/proofmesh-heartbeat" in (root / "proofmesh/worker.py").read_text()
    compile(probe, "healthcheck", "exec")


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
    (tmp_path / "worker").mkdir()
    (tmp_path / "worker/worker.pyz").touch()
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
