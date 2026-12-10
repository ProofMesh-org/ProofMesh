import json
import os
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager

import pytest

from proofmesh import import_gap
from proofmesh.db import ProofMeshDB
from proofmesh.smoke import MODULE
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, run_toolkit_guards


@pytest.fixture
def svc(tmp_path):
    with closing(ProofMeshDB(tmp_path / "db")) as db:
        yield ProofMeshService(db, Verifier("mock"))


def children(*names):
    return [{"node_id": name, "statement": "True"} for name in names]


def test_replace_dead_subtree(svc, checked_failure):
    svc.create_task(MODULE, "True", task_id="toy", root_node_id="root",
                    child_specs=children("left", "right"), glue_proof="by exact left")
    svc.claim_node("left", "one", model_id="gpt-6-sol")
    svc.submit_refinement("left", "one", children("stuck", "leased"), "by exact stuck")
    svc.claim_node("leased", "worker", model_id="gpt-5.4")
    for family in ("a", "b"):
        svc.claim_node("stuck", family, family, model_id="gpt-5.4")
        checked_failure(svc, "stuck")
        outcome = svc.report_failure("stuck", family, "STATEMENT_FALSE", "counterexample")
    assert outcome["status"] == "NEEDS_REPLAN"
    with pytest.raises(ValueError, match="bound by parent glue"):
        svc.replan_node("stuck", new_statement="False")
    with pytest.raises(ValueError, match="frozen root"):
        svc.replan_node("root", new_statement="False")
    recovered = svc.replan_node("stuck")
    revived = next(n for n in recovered["nodes"] if n["node_id"] == "stuck")
    assert (revived["version"], revived["status"], revived["negative_cache"]) == (2, "OPEN", [])
    with pytest.raises(ValueError):
        svc.replan_node("left", child_specs=children("newA", "newB"), glue_proof="by fail")
    assert svc.submit_proof("leased", "worker", "by fail")["ok"] is False
    svc.save_checkpoint("leased", "worker", release=True)
    overview = svc.replan_node("root", child_specs=children("newA", "newB"), glue_proof="by exact newA")
    for n in overview["nodes"]:
        if n["node_id"] in ("left", "right", "stuck", "leased"):
            assert (n["status"], n["claimed_by"], n["lease_expires_at"]) == ("PRUNED", None, None)
    with pytest.raises(ValueError):
        svc.replan_node("left")
    for name in ("newA", "newB"):
        svc.claim_node(name, "worker", model_id="gpt-5.4")
        assert svc.submit_proof(name, "worker", "by trivial")["ok"]
    merged = svc.get_merged_proof("toy")
    assert merged["status"] == "MERGED" and "stuck" not in merged["merged_source"]
    svc.replan_node("root")
    assert svc.get_merged_proof("toy")["merged_source"] is None


@contextmanager
def team_server(svc, tokens=None, *, token=None, **options):
    with ProofMeshHTTPServer(("127.0.0.1", 0), svc, token=token, tokens=tokens, **options) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def test_import_projection(tmp_path, monkeypatch):
    secret = os.urandom(20).hex()
    gap = dict(id="L-demo-toy", module=MODULE, statement="True", imports=[], handle=secret, path=secret)
    lease = tmp_path / "goldbach-lease.json"
    lease.write_text(json.dumps(dict(gap=gap, token=secret, path=secret)))
    safe = import_gap.load_goldbach_lease(lease)
    assert safe == dict(task_id="L-demo-toy", module_name=MODULE, frozen_statement="True", imports=[])
    db_path = tmp_path / "import.db"
    skeleton = tmp_path / "skeleton.json"
    skeleton.write_text(json.dumps(dict(child_specs=children("a", "b"), glue_proof="by exact a")))
    import_gap.main([str(lease), "--db", str(db_path), "--skeleton", str(skeleton), "--verifier-backend", "mock"])
    with closing(ProofMeshDB(db_path)) as db:
        assert secret not in "\n".join(db.conn.iterdump())
        assert db.conn.execute("SELECT status FROM nodes WHERE parent_node_id IS NULL").fetchone()[0] == "DECOMPOSED"

    class Response:
        status = 200

        def close(self):
            pass

    class Receiver:
        def open(self, request, timeout):
            assert json.loads(request.data) == safe
            assert secret not in str(request.headers)
            return closing(Response())
    monkeypatch.setattr(import_gap, "build_opener", lambda *args: Receiver())
    import_gap.main([str(lease), "--url", "https://example.invalid/api/tasks"])


def test_real_axiom_audit(lean_project):
    project, lake = lean_project
    verifier = Verifier("lean", project_dir=project, lean_bin=lake.parent)
    cases = [
        ("theorem good : True := True.intro", "good"),
        ("theorem ext : True = True := propext Iff.rfl", "ext"),
        ("import Audit\ntheorem bad : False := untrusted", "bad"),
    ]

    def audit(case):
        source, name = case
        return verifier.check_axioms(source, name, allowed_imports={"Audit"} if name == "bad" else set())

    with ThreadPoolExecutor(max_workers=2) as pool:
        good, ext, bad = pool.map(audit, cases)
    assert good.ok and ext.ok
    assert bad.compiler_checked and not bad.ok and "unapproved axioms: untrusted" in bad.diagnostic
    assert not verifier.check_axioms("axiom bad : False\ntheorem useBad : False := bad", "useBad").guard_ok


def test_toolkit_invocation(tmp_path, monkeypatch):
    script = tmp_path / "scripts/check_guards.py"
    script.parent.mkdir()
    script.write_text("import json, sys\nprint(json.dumps(sys.argv[1:]))\n")
    for key in ("PROOFMESH_TOOLKIT_DIR", "PROOFMESH_GOLDBACH_REPO"):
        monkeypatch.delenv(key, raising=False)
    source = tmp_path / "Joined.lean"
    params = dict(module=MODULE, rel_path="lean/Joined.lean", community_imports=("X", "Y"))
    assert run_toolkit_guards(source, **params) is None
    monkeypatch.setenv("PROOFMESH_TOOLKIT_DIR", str(tmp_path))
    monkeypatch.setenv("PROOFMESH_GOLDBACH_REPO", str(tmp_path))
    result = run_toolkit_guards(source, **params)
    assert json.loads(result.stdout) == [str(source), "--repo", str(tmp_path), "--module", MODULE,
                                         "--rel-path", "lean/Joined.lean", "--community-imports", "X,Y"]


def test_maintenance_cli_gates_running_host(svc):
    from urllib.error import HTTPError
    from urllib.request import Request, urlopen
    from proofmesh.cli import main

    command = ["--db", str(svc.db.path)]
    with team_server(svc) as url:
        assert main(["maintenance", "on", *command]) == 0
        for request in (Request(url + "/api/health"), Request(url + "/mcp", data=b"{}")):
            with pytest.raises(HTTPError) as blocked:
                urlopen(request)
            assert blocked.value.code == 503
            assert json.load(blocked.value)["error"] == "host_maintenance"
        assert main(["maintenance", "off", *command]) == 0
        with urlopen(url + "/api/health") as restored:
            assert restored.status == 200
