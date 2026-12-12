from pathlib import Path

import yaml


def test_participant_compose_matches_worker():
    root = Path(__file__).resolve().parents[1]
    service = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())["services"]["verifier"]
    assert service["command"] == ["--sandbox-external", "--only-own"]
    assert service["cap_drop"] == ["ALL"]
    assert service["environment"]["PROOFMESH_TOKEN"].startswith("${PROOFMESH_TOKEN:?")
    assert service["environment"]["PROOFMESH_CONTAINER_READINESS"] == "1"
    probe = service["healthcheck"]["test"][-1]
    assert "/tmp/proofmesh-heartbeat" in probe and "TOKEN" not in probe
    assert "/tmp/proofmesh-heartbeat" in (root / "proofmesh/worker.py").read_text()
    compile(probe, "healthcheck", "exec")


def test_participant_publish_requires_explicit_default_branch_request():
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)
    assert workflow["on"]["workflow_dispatch"]["inputs"]["version_tag"]["required"] == "true"
    assert workflow["permissions"] == {"contents": "read"}
    publish = workflow["jobs"]["publish"]
    assert publish["needs"] == ["test", "release-request"]
    assert publish["if"] == "needs.release-request.outputs.tag != ''"
    request = workflow["jobs"]["release-request"]
    assert request["if"] == (
        "(github.event_name == 'push' || github.event_name == 'workflow_dispatch') && "
        "github.ref == format('refs/heads/{0}', github.event.repository.default_branch)"
    )
    tag = (root / "deploy/verifier/release-tag").read_text().strip()
    compose = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())
    assert compose["services"]["verifier"]["image"] == f"ghcr.io/proofmesh-org/proofmesh-verifier:{tag}"
    steps = publish["steps"]
    check = next(i for i, step in enumerate(steps) if "REQUESTED_TAG" in step.get("env", {}))
    login = next(i for i, step in enumerate(steps) if step.get("uses", "").startswith("docker/login-action"))
    assert check < login
    assert '[[ "$image" == "ghcr.io/proofmesh-org/proofmesh-verifier:$REQUESTED_TAG" ]]' in steps[check]["run"]
