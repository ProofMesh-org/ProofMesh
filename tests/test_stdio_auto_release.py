import json

from proofmesh.mcp_stdio import claim_window


def test_claim_window_accepts_an_omitted_agent_id():
    response = {"result": {"isError": False, "content": [
        {"type": "text", "text": json.dumps({"node_id": "root", "lease_epoch": 2})}]}}
    assert claim_window("claim_node", {"node_id": "root"}, response) == {
        "node_id": "root", "lease_epoch": 2}
