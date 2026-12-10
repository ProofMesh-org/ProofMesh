import json
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from threading import Barrier

from proofmesh import goldbach_policy
from proofmesh.db import ProofMeshDB


def test_concurrent_writable_opens_import_sidecars_once(tmp_path):
    path = tmp_path / "proofmesh.state"
    # The previous Host has initialized the database and written both sidecars.
    with closing(ProofMeshDB(path)):
        pass
    pool_file = tmp_path / "proofmesh.state.goldbach-pool.json"
    policy_file = tmp_path / "proofmesh.state.goldbach-policy.json"
    pool = {"focus_limit": 2, "ids": ["L-one", "L-two"]}
    policy = {"enabled": True, "mode": "manual", "focus_limit": 1, "task_ids": ["L-two"]}
    pool_file.write_text(json.dumps(pool))
    policy_file.write_text(json.dumps(policy))

    with closing(ProofMeshDB(path, read_only=True)) as reader:
        before = goldbach_policy.snapshot(reader)
        assert before["pool_version"] == before["version"] == 0

    ready = Barrier(2)

    def open_writer():
        ready.wait(timeout=10)
        with closing(ProofMeshDB(path)) as db:
            return goldbach_policy.snapshot(db)

    with ThreadPoolExecutor(max_workers=2) as writers:
        futures = [writers.submit(open_writer) for _ in range(2)]
        first, second = [future.result() for future in futures]
    assert first == second
    assert first["pool_version"] == first["version"] == 1
    assert first["candidates"] == pool["ids"]
    assert first["default"]["focus_limit"] == pool["focus_limit"]
    assert first["value"] == policy
    assert json.loads(pool_file.read_text()) == pool
    assert json.loads(policy_file.read_text()) == policy


def test_upgrade_preserves_existing_pg_row_and_imports_missing_peer(tmp_path):
    path = tmp_path / "proofmesh.state"
    with closing(ProofMeshDB(path)) as db:
        goldbach_policy.publish_pool(db, 2, ["L-pg"])
    (tmp_path / "proofmesh.state.goldbach-pool.json").write_text("stale, invalid JSON")
    policy_file = tmp_path / "proofmesh.state.goldbach-policy.json"
    policy_file.write_text(json.dumps({"enabled": False, "mode": "auto", "focus_limit": 1, "task_ids": []}))
    with closing(ProofMeshDB(path)) as db:
        view = goldbach_policy.snapshot(db)
        assert view["candidates"] == ["L-pg"] and view["pool_version"] == 1
        assert view["value"]["enabled"] is False and view["version"] == 1
        goldbach_policy.update(db, view["value"], None, expected_version=1)
    with closing(ProofMeshDB(path)) as db:
        current = goldbach_policy.snapshot(db)
        assert current["value"] == current["default"] and current["version"] == 2
