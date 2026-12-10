import json
import secrets
from contextlib import closing
from dataclasses import replace
from urllib.error import HTTPError

import pytest

from suite_helpers import case_context, mock_service

from proofmesh import cli
from proofmesh.db import SCHEMA, ProofMeshDB
from proofmesh.demo_task import MODULE
from proofmesh.exploration import handoff_only, research_session
from proofmesh.rpc import DECOMPOSITION_GUIDANCE, dispatch, tool_definition, tools_for_role
from proofmesh.service import ProofMeshService, validate_token_usage
from proofmesh.verifier import Verifier
from test_mcp_and_merger import http, rpc
from test_v02_ops import children, team_server

TASK = dict(module_name=MODULE, frozen_statement="True", root_node_id="root", task_id="toy")


@pytest.fixture
def svc(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    with closing(ProofMeshDB(tmp_path / "board.db", lease_ttl=1500)) as db:
        yield ProofMeshService(db, Verifier("mock"))


def members(svc):
    return {m["member"]: m for m in svc.get_task_credits("toy")["members"]}


def sessions(svc):
    return [dict(r) for r in svc.db.conn.execute("SELECT * FROM contribution_sessions ORDER BY session_id")]


def test_report_presence_mcp_updates_live_model_without_claiming(svc):
    call = lambda name, arguments: dispatch(
        svc,
        {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
         "params": {"name": name, "arguments": arguments}},
        member_id="alice", role="prover", roles={"prover"},
    )

    initialized = dispatch(
        svc, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        member_id="alice", role="prover", roles={"prover"},
    )
    assert "report_presence" in initialized["result"]["instructions"]
    assert DECOMPOSITION_GUIDANCE in initialized["result"]["instructions"]
    scope = research_session.set("assigned-work")
    restricted = handoff_only.set(True)
    try:
        handoff = dispatch(svc, {"jsonrpc": "2.0", "id": 2, "method": "initialize"},
                           member_id="alice", role="prover", roles={"prover"})
        assert "instructions" not in handoff["result"]
    finally:
        handoff_only.reset(restricted)
        research_session.reset(scope)
    assert "report_presence" in tools_for_role("prover")
    schema = tool_definition("report_presence")["inputSchema"]
    assert schema["required"] == ["model_id"]
    assert "codex" in schema["properties"]["harness"]["enum"]

    call("report_presence", {"model_id": "deepseek-v4.1-flash", "harness": "deepseek-harness"})
    result = call("report_presence", {"model_id": "gpt-6.1-sol", "harness": "codex"})
    assert result["result"]["isError"] is False
    payload = json.loads(result["result"]["content"][0]["text"])
    assert (payload["member"], payload["model_id"], payload["harness"], payload["attribution"]) == (
        "alice", "gpt-6.1-sol", "codex", "MEMBER_REPORTED")

    # A catalog lookup may classify another model; it must not overwrite session identity.
    call("get_model_tiers", {"model_id": "deepseek-v4.1-flash"})
    live = svc.get_cluster_live()
    alice, = [member for member in live["online"]["provers"]["members"] if member["member"] == "alice"]
    assert (alice["model_id"], alice["harness"], alice["model_tier"]) == ("gpt-6.1-sol", "codex", "S")
    assert sessions(svc) == []

    call("report_presence", {"model_id": "unknown"})
    alice, = [m for m in svc.get_cluster_live()["online"]["provers"]["members"] if m["member"] == "alice"]
    assert alice["model_id"] == "unknown"


def test_report_presence_requires_member_and_prevents_identity_spoofing(svc):
    message = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "report_presence",
                          "arguments": {"model_id": "gpt-6.1-sol", "harness": "codex"}}}
    assert dispatch(svc, message)["error"]["code"] == -32003
    spoofed = {**message, "params": {**message["params"], "arguments": {
        **message["params"]["arguments"], "member_id": "bob"}}}
    assert dispatch(svc, spoofed, member_id="alice", role="prover")["error"]["code"] == -32602
    assert svc.db.conn.execute("SELECT COUNT(*) FROM member_presence").fetchone()[0] == 0


def test_time_verifications_and_retry(svc, monkeypatch):
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    svc.create_task(**TASK)
    svc.claim_node("root", "idle", model_id="gpt-5.4")
    now += 1600
    report = svc.get_leaderboard()
    svc.db.reclaim_expired_leases()
    idle, = sessions(svc)
    assert (idle["outcome"], idle["active_seconds"], idle["ended_at"]) == ("EXPIRED_INITIAL_INACTIVITY", 0, now)
    assert report["members"][0]["share_pct"] == 0
    svc.claim_node("root", "active", model_id="gpt-5.4")
    verify = svc.verifier.verify
    monkeypatch.setattr(svc.verifier, "verify", lambda *a, **kw: replace(verify(*a, **kw), duration_ms=150))
    now += 60
    svc.renew_lease("root", "active")
    now += 30
    assert svc.verify_draft("root", "active", "by trivial")["ok"]
    now += 30
    assert not svc.submit_proof("root", "active", "by fail", tokens_used=150000)["ok"]
    now += 60
    active = members(svc)["active"]
    assert (active["active_seconds"], active["active_minutes"], active["verify_calls"]) == (120, 2, 2)
    assert sessions(svc)[1]["outcome"] == "ACTIVE" and active["self_reported_tokens"] == 0
    assert svc.submit_proof("root", "active", "by trivial", tokens_used=123)["ok"]
    active = members(svc)["active"]
    assert (active["active_minutes"], active["verify_calls"], active["compile_seconds"]) == (3, 3, .45)
    assert (active["share_pct"], active["self_reported_tokens"]) == (100, 123)
    assert sessions(svc)[1]["outcome"] == "VERIFIED"


def test_invalid_usage_is_atomic_and_precedes_compile(svc, monkeypatch):
    svc.create_task(**TASK)
    svc.claim_node("root", "x", model_id="gpt-5.4")
    monkeypatch.setattr(svc.verifier, "verify", lambda *a, **kw: pytest.fail("invalid usage reached verifier"))
    before = sessions(svc)
    for usage in [
        dict(tokens_used=True), dict(input_tokens=False), dict(output_tokens=-1), dict(input_tokens=3.5),
        dict(tokens_used=2**62 + 1), dict(tokens_used=3, input_tokens=2, output_tokens=2),
    ]:
        with case_context(usage=usage):
            for method, args, kw in [
                (svc.submit_proof, ("root", "x", "by trivial"), {}),
                (svc.submit_refinement, ("root", "x", children("a", "b"), "by exact a"), {}),
                (svc.save_checkpoint, ("root", "x", "a"), {"release": True}),
                (svc.report_failure, ("root", "x", "LOCAL_STUCK", "stuck"), {}),
                (svc.replan_node, ("root",), {"proof_body": "by trivial"}),
            ]:
                with pytest.raises(ValueError, match="token"):
                    method(*args, **kw, **usage)
            assert sessions(svc) == before


def test_token_boundary_roundtrips_and_accumulates(svc):
    for usage, expected in [
        ({}, (0, 0, 0)), (dict(tokens_used=17), (0, 0, 17)),
        (dict(input_tokens=4, output_tokens=5), (4, 5, 9)),
        (dict(tokens_used=10, input_tokens=4, output_tokens=5), (4, 5, 10)),
        (dict(output_tokens=0), (0, 0, 0)),
    ]:
        assert validate_token_usage(**usage) == expected, usage
    svc.create_task(**TASK)
    svc.claim_node("root", "x", model_id="gpt-5.4")
    maximum = 2**62
    svc.save_checkpoint("root", "x", "", input_tokens=maximum, output_tokens=maximum)
    svc.save_checkpoint("root", "x", "", input_tokens=maximum)
    svc.report_failure("root", "x", "LOCAL_STUCK", "stuck", tokens_used=7)
    x = members(svc)["x"]
    assert (x["self_reported_input_tokens"], x["self_reported_output_tokens"],
            x["self_reported_tokens"]) == (2 * maximum, maximum, 3 * maximum + 7)
    assert svc.get_leaderboard()["models"][0]["self_reported_tokens"] == 3 * maximum + 7


def test_slots_current_impact_and_global_grouping(svc, monkeypatch):
    now = 10000
    monkeypatch.setattr("time.time", lambda: now)
    svc.create_task(**TASK)
    assert svc.get_task_credits("toy")["contributors"] == []
    svc.claim_node("root", "alice:cursor", model_id="claude-opus-5", harness="cursor")
    svc.save_checkpoint("root", "alice:cursor", note="split into two cases")
    now += 600
    svc.submit_refinement("root", "alice:cursor", children("first", "second"), "by exact first")
    svc.claim_node("first", "alice:codex-1", model_id="gpt-5.4", harness="codex")
    svc.submit_proof("first", "alice:codex-1", "by\n\n  trivial", input_tokens=30, output_tokens=20)
    a = members(svc)["alice"]
    assert (a["models"], a["harnesses"]) == (["claude-opus-5", "gpt-5.4"], ["codex", "cursor"])
    assert (a["sessions"], a["verified_leaves"], a["accepted_decompositions"], a["verified_lines"]) == (2, 1, 1, 3)
    assert (a["impact_score"], a["effort_score"], a["total_score"], a["share_pct"]) == (6, .67, 6.67, 100)
    credits = svc.get_task_credits("toy")
    assert [c["contributor"] for c in credits["contributors"]] == ["alice:codex-1", "alice:cursor"]
    svc.create_task(**{**TASK, "task_id": "other", "root_node_id": "otherRoot"})
    svc.replan_node("otherRoot", proof_body="by trivial", contributor="alice:codex-2", model_id="gpt-5.4",
                    harness="codex", tokens_used=60)
    board = svc.get_leaderboard()
    assert (board["tasks_total"], board["tasks_merged"]) == (2, 1)
    assert len(board["members"]) == 1 and board["members"][0]["sessions"] == 3
    c, g = board["models"]
    assert (c["model_id"], c["accepted_decompositions"], c["active_minutes"]) == ("claude-opus-5", 1, 10)
    assert (g["model_id"], g["verified_leaves"], g["self_reported_tokens"], g["sessions"]) == ("gpt-5.4", 2, 110, 2)
    assert {h["harness"]: h["sessions"] for h in board["harnesses"]} == {"cursor": 1, "codex": 2}
    assert svc.get_task_credits("toy") == credits


def test_efficiency_boards_group_model_case_and_unknown_harness(svc):
    for node, model, harness, tokens in (
        ("first", "GPT-5.4", "unknown", 20),
        ("second", "gpt-5.4", "other", 30),
    ):
        svc.create_task(**{**TASK, "task_id": node, "root_node_id": node})
        svc.claim_node(node, "solver", model_id=model, harness=harness)
        svc.submit_proof(node, "solver", "by trivial", tokens_used=tokens)

    board = svc.get_leaderboard()
    model_row, = board["models"]
    harness_row, = board["harnesses"]
    assert model_row["model_id"] == "gpt-5.4"
    assert harness_row["harness"] == "other"
    for row in (model_row, harness_row):
        assert (row["verified_leaves"], row["sessions"], row["self_reported_tokens"]) == (2, 2, 50)


def test_handoff_dedup_and_version(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_L2_IMAGE", raising=False)
    for finisher, expected in [("bob", 1), ("alice:other", 0)]:
        with mock_service(tmp_path / f"handoff-{expected}.db", lease_ttl=1500) as svc:
            svc.create_task(**TASK)
            for slot in ("alice:a", "alice:b"):
                svc.claim_node("root", slot, model_id="gpt-5.4")
                svc.save_checkpoint("root", slot, "", note="use True.intro", release=True)
            svc.claim_node("root", "empty", model_id="gpt-5.4")
            svc.save_checkpoint("root", "empty", "  ", release=True)
            svc.claim_node("root", finisher, model_id="gpt-5.4")
            svc.submit_proof("root", finisher, "by trivial")
            rows = members(svc)
            assert rows[finisher.split(":")[0]]["verified_leaves"] == 1
            assert rows["alice"]["assisted_handoffs"] == expected
            assert rows["alice"]["impact_score"] == (0 if expected else 6)
            assert rows["empty"]["assisted_handoffs"] == 0
            svc.replan_node("root", proof_body="by trivial", contributor="new")
            assert members(svc)["alice"]["assisted_handoffs"] == 0


def test_replan_reports_and_pruning(svc, monkeypatch, checked_failure):
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    svc.create_task(**TASK, child_specs=children("problem", "busy"), glue_proof="by exact problem")
    for name, family in (("alice", "gpt"), ("alice", "gpt"), ("bob", "claude")):
        svc.claim_node("problem", name, family, model_id="gpt-5.4")
        checked_failure(svc, "problem")
        response = svc.report_failure("problem", name, "STATEMENT_FALSE", "counterexample", tokens_used=12)
    assert response["status"] == "NEEDS_REPLAN"
    assert members(svc)["alice"]["useful_replan_triggers"] == 0
    svc.replan_node("problem", proof_body="by trivial", tokens_used=30)
    assert {m: members(svc)[m]["useful_replan_triggers"] for m in ("alice", "bob")} == {"alice": 1, "bob": 1}
    svc.claim_node("busy", "worker", model_id="gpt-5.4")
    now += 80
    svc.force_release_node("busy")
    svc.replan_node("root", child_specs=children("fresh"), glue_proof="by exact fresh", output_tokens=7)
    rows = members(svc)
    assert rows["alice"]["useful_replan_triggers"] == rows["bob"]["useful_replan_triggers"] == 0
    assert rows["worker"]["active_seconds"] == 0
    assert [s["outcome"] for s in sessions(svc)][-2:] == ["FORCE_RELEASED", "PLANNER_REPLAN"]
    assert (rows["planner"]["accepted_decompositions"], rows["planner"]["verified_leaves"],
            rows["planner"]["verify_calls"], rows["planner"]["self_reported_tokens"]) == (0, 0, 2, 37)
    assert svc.get_task_credits("toy")["contributors"] == []


def test_passive_release_and_effort_cap(svc, monkeypatch):
    now = 1000
    monkeypatch.setattr("time.time", lambda: now)
    svc.create_task(**TASK, child_specs=children("first", "second"), glue_proof="by exact first")
    svc.claim_node("first", "idle", model_id="gpt-5.4")
    now += 599
    svc.force_release_node("first")
    idle, = sessions(svc)
    assert (idle["outcome"], idle["active_seconds"]) == ("FORCE_RELEASED", 0)
    svc.claim_node("first", "spender", available_minutes=120, model_id="gpt-5.4")
    svc.verify_draft("first", "spender", "by fail")
    for _ in range(5):
        now += 1200
        svc.renew_lease("first", "spender")
    svc.report_failure("first", "spender", "LOCAL_STUCK", "exhausted", tokens_used=50_000_000)
    for node in ("first", "second"):
        svc.claim_node(node, "solver", model_id="gpt-5.4")
        svc.submit_proof(node, "solver", "by trivial")
    solver, spender, idle = svc.get_leaderboard()["members"]
    assert solver["member"] == "solver" and solver["impact_score"] == 12
    assert spender["member"] == "spender" and spender["effort_score"] == 10 and spender["impact_score"] == 0
    assert solver["share_pct"] == round(solver["total_score"] / (solver["total_score"] + 10) * 100, 1)


def test_http_mcp_cli_and_console(svc, tmp_path, capsys):
    svc.create_task(**TASK)
    member = "名字\n#### headline\u202e"
    svc.claim_node("root", member, model_id="gpt-5.4")
    svc.submit_proof("root", member, "by trivial", tokens_used=100)
    planner, prover = secrets.token_hex(), secrets.token_hex()
    identities = {planner: dict(role="planner", member_id="lead"), prover: dict(role="prover", member_id="peer")}
    with team_server(svc, identities) as base:
        board = svc.get_leaderboard()
        for token in identities:
            assert json.loads(http(base, "/api/leaderboard", token=token)[1]) == board
        with pytest.raises(HTTPError) as exc:
            http(base, "/api/leaderboard")
        assert exc.value.code == 401
        credits = json.loads(http(base, "/api/tasks/toy/credits", token=prover)[1])
        assert {"members", "totals", "scoring_formula", "primary_model", "primary_harness",
                "contributors", "attribution_markdown"} <= credits.keys()
        for md in (credits["attribution_markdown"], board["leaderboard_markdown"]):
            assert "\n    名字 #### headline" in md and "\n#### headline" not in md and "\u202e" not in md
        request = rpc("tools/call", {"name": "get_leaderboard", "arguments": {}})
        allowed = json.loads(http(base, "/mcp", request, planner)[1])["result"]
        assert json.loads(allowed["content"][0]["text"]) == board
        assert json.loads(http(base, "/mcp", request, prover)[1])["error"]["code"] == -32003
        source = ["--db", str(tmp_path / "board.db")]
        assert cli.main(["leaderboard", *source, "--json"]) == 0
        assert json.loads(capsys.readouterr().out) == board
        assert cli.main(["leaderboard", *source]) == 0
        assert capsys.readouterr().out.rstrip() == board["leaderboard_markdown"]
        discovery = json.loads(http(base, "/")[1])
        assert discovery["api_mode"] == "headless"
        assert discovery["endpoints"]["leaderboard"] == "/api/leaderboard"
        assert member not in json.dumps(discovery)
    for tool in ("submit_proof", "submit_refinement", "save_checkpoint", "report_failure", "replan_node"):
        schema = tool_definition(tool)["inputSchema"]
        for key in ("tokens_used", "input_tokens", "output_tokens"):
            field = schema["properties"][key]
            assert key not in schema["required"]
            assert (field["type"], field["minimum"], field["maximum"]) == ("integer", 0, 2**62)


def test_upgrade_existing_credits_and_inflight_lease(tmp_path, monkeypatch):
    monkeypatch.setattr("time.time", lambda: 100)
    path = tmp_path / "legacy.db"
    with closing(ProofMeshDB(path)) as db, db.transaction() as conn:
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES(?,?,?,?,?)",
                     ("toy", MODULE, "True", "[]", "mock"))
        conn.execute("""INSERT INTO nodes(node_id,task_id,statement,imports,status,contributor,verified_body)
                        VALUES('old','toy','True','[]','VERIFIED','alice:old','by trivial')""")
        conn.execute("""INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_epoch,lease_expires_at)
                        VALUES('work','toy','True','[]','LEASED','bob',3,200)""")
    for _ in range(2):
        with closing(ProofMeshDB(path)) as db:
            service = ProofMeshService(db, Verifier("mock"))
            rows = members(service)
            assert rows["alice"]["verified_leaves"] == 1 and rows["alice"]["sessions"] == 0
            assert rows["bob"]["sessions"] == 1 and rows["bob"]["active_seconds"] == 0
    with closing(ProofMeshDB(path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        service.save_checkpoint("work", "bob", "draft", release=True, tokens_used=123)
        assert members(service)["bob"]["self_reported_tokens"] == 123


def test_productive_split_shares_and_numeric_templates(svc):
    svc.create_task(**TASK)
    svc.claim_node("root", "planner", model_id="claude-opus-5")
    specs = [{"node_id": "left", "statement": "1 = 1", "difficulty": "hard"},
             {"node_id": "right", "statement": "True", "difficulty": "chore"}]
    svc.submit_refinement("root", "planner", specs, "by trivial")
    assert members(svc)["planner"]["impact_score"] == 0
    for node, member in (("left", "solver"), ("right", "planner:second")):
        svc.claim_node(node, member, model_id="claude-opus-5")
        svc.submit_proof(node, member, "by trivial")
    board = members(svc)
    assert board["solver"]["impact_score"] == 14
    assert board["planner"]["impact_score"] == 4.9
    with svc.db.transaction() as conn:
        conn.execute("UPDATE nodes SET statement='2 = 2' WHERE node_id='right'")
    assert members(svc)["planner"]["impact_score"] == 2
