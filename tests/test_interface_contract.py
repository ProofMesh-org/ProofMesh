"""#273 conformance: pin the interface-contract semantics registered in docs/INTERFACE_CONTRACT.md."""
from contextlib import closing

from proofmesh.db import ProofMeshDB
from proofmesh.rpc import dispatch, tools_for_role
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def test_summary_open_count_excludes_dispatch_paused_nodes():
    """Contract §4: summary OPEN count excludes dispatch-paused nodes; detail still shows them OPEN."""
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task("Conjectures.Demo.Summary", "True", task_id="contract", root_node_id="root")
        assert svc.get_task_summary("contract", limit=5)["counts"]["OPEN"] == 1
        svc.set_node_dispatch(["root"], True, reason="conformance", category="MANUAL")
        summary = svc.get_task_summary("contract", limit=5)
        assert summary["counts"]["OPEN"] == 0
        assert summary["paused_count"] == 1
        detail = svc.get_task_summary("contract", limit=5, node_id="root")
        assert detail["node"]["status"] == "OPEN"


def test_role_visible_tools_match_contract():
    """Contract §3: prover base lacks planner tools; planner adds them; verifier is denied MCP."""
    prover = tools_for_role("prover")
    assert "claim_node" in prover and "create_task" not in prover
    planner = tools_for_role("planner")
    assert "create_task" in planner and "claim_node" in planner
    response = dispatch(None, {"jsonrpc": "2.0", "id": 1, "method": "initialize"}, role="verifier")
    assert response is not None and response["error"]["code"] == -32003