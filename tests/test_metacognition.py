"""Deterministic metacognition monitor: parsing, signals, transport and CLI."""

import json
import time
from contextlib import closing

import pytest

from proofmesh import cli
from proofmesh import service as service_module
from proofmesh.db import ProofMeshDB
from proofmesh.metacognition import POLICY, parse_guidance_meta
from proofmesh.rpc import dispatch, tool_definition, tools_for_role
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def service():
    with closing(ProofMeshDB(":memory:")) as db:
        yield ProofMeshService(db, Verifier("mock"), enable_metacognition=True)


def _codes(report, node_id=None):
    if node_id is None:
        nodes = report["nodes"]
    else:
        nodes = [node for node in report["nodes"] if node["node_id"] == node_id]
    return {signal["code"] for node in nodes for signal in node["signals"]}


def test_parse_guidance_meta():
    assert parse_guidance_meta("")["present"] is False
    parsed = parse_guidance_meta("[meta] 预计 15min·A；伪证：n=2 的反例；退出：同族失败 2 次→重拆")
    assert parsed["present"] is True
    assert parsed["expected_minutes"] == 15.0
    assert parsed["expected_tier"] == "A"
    assert "n=2" in parsed["falsification"]
    assert "同族失败" in parsed["exit_condition"]
    assert parse_guidance_meta("普通指导，没有预测行")["expected_tier"] is None


def test_monitor_is_off_by_default():
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(**task("tree"))
        report = svc.get_metacognition_report("tree")
        assert report["enabled"] is False and report["available"] is False
        assert report["summary"]["nodes"] == 0 and report["nodes"] == []
        call = dict(jsonrpc="2.0", id=1, method="tools/call",
                    params={"name": "get_metacognition_report", "arguments": {"task_id": "tree"}})
        answer = dispatch(svc, call, role="planner")
        payload = json.loads(answer["result"]["content"][0]["text"])
        assert payload["enabled"] is False and answer["result"]["isError"] is False
        keys, tokens = roster(owner="planner")
        with team_server(svc, tokens) as base:
            status, body = request(base, "/api/tasks/tree/metacognition", token=keys["owner"])
        assert status == 200 and body["enabled"] is False


def test_page_toggles_the_optional_block():
    from proofmesh.dashboard import render

    disabled, enabled = render(False), render(True)
    assert "const PM_METACOGNITION = false;" in disabled
    assert "const PM_METACOGNITION = true;" in enabled
    assert "__PROOFMESH_METACOGNITION__" not in enabled


def test_report_flags_missing_prediction_and_guidance(service):
    service.create_task(**task("tree"))
    report = service.get_metacognition_report("tree", detail="full")
    assert report["task_id"] == "tree" and report["policy"] == POLICY
    assert {"META_MISSING", "GUIDANCE_EMPTY"} <= _codes(report)
    assert report["summary"]["meta_coverage"] == 0.0
    assert report["summary"]["highest_severity"] == "info"


def test_report_flags_routing_contradiction(service):
    service.create_task(**task("tree"))
    service.set_node_guidance("treeRoot", "[meta] 预计 10min·C；退出：同族失败 2 次")
    service.set_node_routing("treeRoot", min_tier="A")
    report = service.get_metacognition_report("tree", detail="full")
    assert "TIER_MISMATCH" in _codes(report, "treeRoot")
    assert report["summary"]["meta_coverage"] == 1.0


def test_report_flags_repeats_family_spread_and_churn(service):
    service.create_task(**task("tree"))
    service.set_node_guidance("treeRoot", "[meta] 预计 10min·A；退出：同族失败 2 次")
    service.claim_node("treeRoot", "alice", model_id="deepseek-v4.1-flash")
    service.report_failure("treeRoot", "alice", "LOCAL_STUCK", "first")
    service.claim_node("treeRoot", "bob", model_id="claude-fable-5-2")
    service.report_failure("treeRoot", "bob", "LOCAL_STUCK", "second")
    with service.db.transaction() as conn:
        conn.execute("UPDATE nodes SET replan_count=2 WHERE node_id='treeRoot'")
    report = service.get_metacognition_report("tree", detail="full")
    codes = _codes(report, "treeRoot")
    assert {"SAME_CLASS_REPEAT", "FAMILY_SPREAD", "HIGH_CHURN"} <= codes
    assert report["summary"]["highest_severity"] == "high"
    actions = {action["action"] for action in report["recommended_actions"]}
    assert any("replan_node" in action for action in actions)


def test_report_flags_stale_lease_and_pending_proposal(service):
    service.create_task(**task("tree"))
    service.claim_node("treeRoot", "carol", model_id="claude-fable-5-2")
    with service.db.transaction() as conn:
        conn.execute("UPDATE nodes SET lease_expires_at=? WHERE node_id='treeRoot'", (time.time() - 60,))
        conn.execute("""INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,
            proposer_model_id,proposer_model_family,proposer_harness,proposer_tier,status,keep_children,
            child_specs,glue_proof,glue_helpers,rationale,target_version,created_at)
            VALUES('p1','tree','treeRoot','alice','deepseek-v4.1-flash','deepseek','other','C','PENDING',
                   '[]','[]','by exact','','split',1,?)""", (time.time(),))
    report = service.get_metacognition_report("tree", detail="full")
    assert "STALE_LEASE" in _codes(report, "treeRoot")
    assert "PENDING_PROPOSALS" in {signal["code"] for signal in report["global_signals"]}
    assert report["summary"]["pending_proposals"] == 1


def test_mcp_tool_contract_and_role_gate(service):
    assert "get_metacognition_report" in tools_for_role("planner")
    assert "get_metacognition_report" not in tools_for_role("prover")
    schema = tool_definition("get_metacognition_report")["inputSchema"]
    assert schema["required"] == ["task_id"] and schema["additionalProperties"] is False
    assert schema["properties"]["detail"]["enum"] == ["summary", "full"]
    service.create_task(**task("tree"))
    call = dict(jsonrpc="2.0", id=1, method="tools/call",
                params={"name": "get_metacognition_report", "arguments": {"task_id": "tree"}})
    denied = dispatch(service, call, role="prover")
    assert denied["error"]["code"] == -32003
    answer = dispatch(service, call, role="planner")
    report = json.loads(answer["result"]["content"][0]["text"])
    assert report["task_id"] == "tree" and report["summary"]["nodes"] == 1
    assert report["detail"] == "summary" and report["nodes"] == []
    full_call = {**call, "id": 2, "params": {"name": "get_metacognition_report",
                                              "arguments": {"task_id": "tree", "detail": "full"}}}
    full = json.loads(dispatch(service, full_call, role="planner")["result"]["content"][0]["text"])
    assert full["detail"] == "full" and len(full["nodes"]) == 1



def test_summary_detail_keeps_counts_but_omits_nodes(service):
    service.create_task(**task("tree"))
    service.set_node_guidance("treeRoot", "[meta] 预计 10min·A")
    full = service.get_metacognition_report("tree", detail="full")
    summary = service.get_metacognition_report("tree", detail="summary")
    assert full["detail"] == "full" and full["nodes"]
    assert summary["detail"] == "summary" and summary["nodes"] == []
    assert summary["summary"] == full["summary"]
    assert summary["recommended_actions"] == full["recommended_actions"]
    with pytest.raises(ValueError, match="detail"):
        service.get_metacognition_report("tree", detail="verbose")


def test_cli_and_rest(service, tmp_path, capsys):
    service.create_task(**task("tree"))
    path = tmp_path / "meta.sqlite"
    with closing(ProofMeshDB(path)) as db:
        ProofMeshService(db, Verifier("mock")).create_task(**task("tree"))
    assert cli.main(["metacognition", "--db", str(path), "tree", "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["task_id"] == "tree"
    assert cli.main(["metacognition", "--db", str(path), "tree"]) == 0
    assert "Metacognition tree" in capsys.readouterr().out

    keys, tokens = roster(owner="planner", bob="prover", ops="admin")
    with team_server(service, tokens) as base:
        assert request(base, "/api/tasks/tree/metacognition", token=keys["bob"])[0] == 403
        status, report = request(base, "/api/tasks/tree/metacognition", token=keys["owner"])
        assert status == 200 and report["task_id"] == "tree" and report["detail"] == "summary"
        status, full = request(base, "/api/tasks/tree/metacognition?detail=full", token=keys["owner"])
        assert status == 200 and full["detail"] == "full" and full["nodes"]
        assert request(base, "/api/tasks/tree/metacognition", token=keys["ops"])[0] == 200



def test_default_detail_is_summary(service):
    service.create_task(**task("tree"))
    report = service.get_metacognition_report("tree")
    assert report["detail"] == "summary" and report["nodes"] == []
    full = service.get_metacognition_report("tree", detail="full")
    assert full["detail"] == "full" and full["nodes"]


def test_full_report_hides_raw_member_and_family(service):
    service.create_task(**task("tree"))
    service.set_node_guidance("treeRoot", "[meta] 预计 10min·A")
    service.claim_node("treeRoot", "secret-agent-42", model_family="secret-family-9",
                       model_id="deepseek-v4.1-flash")
    live = service.get_metacognition_report("tree", detail="full")
    assert live["nodes"][0]["claimed"] is True
    service.report_failure("treeRoot", "secret-agent-42", "LOCAL_STUCK", "one",
                           model_family="secret-family-9")
    report = service.get_metacognition_report("tree", detail="full")
    blob = json.dumps(report, ensure_ascii=False)
    assert "secret-agent-42" not in blob and "secret-family-9" not in blob
    node = report["nodes"][0]
    assert node["claimed"] is False and node["failures"]["family_count"] == 1
    assert "claimed_by" not in node and "model_family" not in node


def test_verified_node_keeps_history_without_intervention(service):
    service.create_task(**task("tree"))
    service.set_node_guidance("treeRoot", "[meta] 预计 10min·A")
    service.claim_node("treeRoot", "alice", model_id="deepseek-v4.1-flash")
    service.report_failure("treeRoot", "alice", "LOCAL_STUCK", "one")
    service.claim_node("treeRoot", "bob", model_id="claude-fable-5-2")
    service.report_failure("treeRoot", "bob", "LOCAL_STUCK", "two")
    service.claim_node("treeRoot", "carol", model_id="gpt-6.2-astra")
    assert service.submit_proof("treeRoot", "carol", "by trivial")["ok"]
    report = service.get_metacognition_report("tree", detail="full")
    node = report["nodes"][0]
    assert node["status"] == "VERIFIED"
    assert node["failures"]["total"] == 2 and node["failures"]["family_count"] == 2
    assert node["signals"] == []
    assert all("treeRoot" not in action["nodes"] for action in report["recommended_actions"])


def test_report_reuses_host_tier_overrides():
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"), enable_metacognition=True,
                               tier_overrides={"custom-a": "A"})
        svc.create_task(**task("tree"))
        svc.claim_node("treeRoot", "alice", model_id="custom-a")
        report = svc.get_metacognition_report("tree", detail="full")
        assert report["nodes"][0]["claimed_tier"] == "A"


def test_remote_cli_forwards_detail(service, capsys):
    service.create_task(**task("tree"))
    keys, tokens = roster(owner="planner")
    with team_server(service, tokens) as base:
        for flags, expected_detail, expect_nodes in (
                ([], "full", True),
                (["--detail", "full"], "full", True),
                (["--detail", "summary"], "summary", False)):
            assert cli.main(["metacognition", "--url", base, "--token", keys["owner"], "tree",
                             "--json", *flags]) == 0
            report = json.loads(capsys.readouterr().out)
            assert report["detail"] == expected_detail
            assert bool(report["nodes"]) is expect_nodes


def _explode(*args, **kwargs):
    raise RuntimeError("monitor exploded")


def test_monitor_failure_is_isolated(service, monkeypatch):
    service.create_task(**task("tree"))
    monkeypatch.setattr(service_module.metacognition, "build_report", _explode)
    report = service.get_metacognition_report("tree")
    assert report["available"] is False and report["degraded"] is True
    assert "RuntimeError" in report["error"] and report["recommended_actions"] == []
    assert report["summary"]["highest_severity"] == "none"
    # Normal work must keep flowing while the monitor is broken.
    service.claim_node("treeRoot", "alice", model_id="deepseek-v4.1-flash")
    assert service.list_open_nodes("tree") == []


def test_missing_monitor_module_degrades(service, monkeypatch):
    service.create_task(**task("tree"))
    monkeypatch.setattr(service_module, "metacognition", None)
    report = service.get_metacognition_report("tree")
    assert report["available"] is False and "unavailable" in report["error"]
    with pytest.raises(KeyError):
        service.get_metacognition_report("missing")


def test_mcp_and_rest_survive_monitor_failure(service, monkeypatch):
    service.create_task(**task("tree"))
    monkeypatch.setattr(service_module.metacognition, "build_report", _explode)
    call = dict(jsonrpc="2.0", id=1, method="tools/call",
                params={"name": "get_metacognition_report", "arguments": {"task_id": "tree"}})
    answer = dispatch(service, call, role="planner")
    payload = json.loads(answer["result"]["content"][0]["text"])
    assert payload["available"] is False and answer["result"]["isError"] is False
    keys, tokens = roster(owner="planner")
    with team_server(service, tokens) as base:
        status, body = request(base, "/api/tasks/tree/metacognition", token=keys["owner"])
    assert status == 200 and body["available"] is False and body["degraded"] is True


def test_cli_degrades_without_failing(tmp_path, capsys, monkeypatch):
    path = tmp_path / "monitor.sqlite"
    with closing(ProofMeshDB(path)) as db:
        ProofMeshService(db, Verifier("mock")).create_task(**task("tree"))
    monkeypatch.setattr(service_module.metacognition, "build_report", _explode)
    assert cli.main(["metacognition", "--db", str(path), "tree"]) == 0
    assert "unavailable" in capsys.readouterr().err
    assert cli.main(["metacognition", "--db", str(path), "tree", "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["degraded"] is True
