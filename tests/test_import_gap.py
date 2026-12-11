"""Regression tests for Goldbach lease imports."""

from contextlib import nullcontext
import json
from types import SimpleNamespace

import pytest

from proofmesh import import_gap


@pytest.fixture
def import_files(tmp_path):
    lease = tmp_path / "lease.json"
    lease.write_text(json.dumps({"gap": {
        "id": "L-demo-1",
        "module": "Conjectures.Demo.GapOne",
        "statement": "True",
        "imports": [],
    }}), encoding="utf-8")
    return lease, tmp_path / "skeleton.json"


@pytest.mark.parametrize("skeleton", [
    {"child_specs": [{"node_id": "child", "statement": "True"}]},
    {"glue_proof": "by trivial"},
    {"glue_helpers": "def toyWitness : Nat := 1"},
])
def test_db_import_rejects_decomposition_before_opening_database(import_files, skeleton, monkeypatch, capsys):
    lease, path = import_files
    path.write_text(json.dumps(skeleton), encoding="utf-8")

    def unexpected_database(_dsn):
        pytest.fail("The decomposed skeleton reached the database")

    monkeypatch.setattr("proofmesh.db.ProofMeshDB", unexpected_database)
    with pytest.raises(SystemExit) as exc:
        import_gap.main([str(lease), "--db", "postgresql://127.0.0.1/toy", "--skeleton", str(path)])

    assert exc.value.code == 2
    output = capsys.readouterr()
    assert "cannot import a decomposed skeleton" in output.err
    assert "Use --url" in output.err
    assert output.out == ""


@pytest.mark.parametrize("skeleton", [None, {
    "shared_prelude": "def toyWitness : Nat := 1",
    "child_specs": [],
    "glue_proof": None,
    "glue_helpers": " ",
}])
def test_db_import_preserves_plain_root_and_shared_prelude(import_files, skeleton, pg_db, monkeypatch, capsys):
    lease, path = import_files
    args = [str(lease), "--db", pg_db.dsn, "--verifier-backend", "mock"]
    monkeypatch.setenv("PROOFMESH_DB_SCHEMA", pg_db.schema)
    if skeleton is not None:
        path.write_text(json.dumps(skeleton), encoding="utf-8")
        args.extend(["--skeleton", str(path)])
    import_gap.main(args)

    assert capsys.readouterr().out == "L-demo-1\n"
    with pg_db.transaction(write=False) as conn:
        task = conn.execute("SELECT shared_prelude FROM tasks WHERE task_id = 'L-demo-1'").fetchone()
        nodes = conn.execute("SELECT node_id, parent_node_id FROM nodes WHERE task_id = 'L-demo-1'").fetchall()
    assert task["shared_prelude"] == (skeleton or {}).get("shared_prelude", "")
    [root] = nodes
    assert root["parent_node_id"] is None


def test_url_import_forwards_decomposed_skeleton(import_files, monkeypatch, capsys):
    lease, path = import_files
    child = {"node_id": "child", "statement": "True", "imports": [], "depends_on": []}
    path.write_text(json.dumps({
        "child_specs": [{**child, "label": "ignored metadata"}],
        "glue_proof": "by trivial",
        "glue_helpers": "def toyWitness : Nat := 1",
        "shared_prelude": "def toyPrelude : Nat := 0",
    }), encoding="utf-8")

    def accept_task(request, *, timeout):
        assert request.full_url == "https://proofmesh.example/api/tasks"
        assert timeout == 180
        payload = json.loads(request.data)
        assert payload["task_id"] == "L-demo-1"
        assert payload["child_specs"] == [child]
        assert payload["glue_proof"] == "by trivial"
        assert payload["helpers"] == "def toyWitness : Nat := 1"
        assert payload["shared_prelude"] == "def toyPrelude : Nat := 0"
        return nullcontext(SimpleNamespace(status=201))

    monkeypatch.setattr(import_gap, "build_opener", lambda _: SimpleNamespace(open=accept_task))
    import_gap.main([str(lease), "--url", "https://proofmesh.example/api/tasks", "--skeleton", str(path)])
    assert capsys.readouterr().out == "L-demo-1\n"
