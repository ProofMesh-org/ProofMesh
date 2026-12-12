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
