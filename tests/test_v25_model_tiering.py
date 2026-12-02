"""Capability classification, routing, role boundaries and existing blackboards."""

import json
import sqlite3
from contextlib import closing

import pytest

from suite_helpers import case_context

from proofmesh import cli, server
from proofmesh.db import ProofMeshDB
from proofmesh.model_tiers import classify_model, load_tier_overrides, tier_distance, validate_tier_overrides
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.verifier import Verifier
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def service():
    with closing(ProofMeshDB(":memory:")) as db:
        yield ProofMeshService(db, Verifier("mock"))


def test_catalog_and_fallbacks():
    for tier, models in [
        ("S", ["gpt-6.2-astra", "gpt-6-astra", "gpt-6.1-sol", "gpt-6.2-sol", "gemini-4-neon",
               "gemini-4-carbon", "claude-fable-5-2", "claude-mythos-5-2", "claude-opus-5-5",
               "openai/gpt-6.2-astra", "gemini-neon", "CODEX/GPT_6.1_SOL-xhigh",
               "claude-fable-5.2", "claude-opus-5.5"]),
        ("A", ["gpt-6.1-terra", "claude-fable-5-1", "gpt-6-sol", "gpt-5.6-sol", "claude-sonnet-5-5",
               "gemini-4-hydrogen", "gpt-5.5-pro", "claude-fable-5", "gemini-4-argon", "claude-opus-5",
               "gpt-5.5", "gemini-4-hydrogen-high"]),
        ("B", ["kimi-k3.1-pro", "moonshot/k3.1-pro", "qwen4-max", "qwen3.8-max", "claude-opus-4-8",
               "gpt-6-luna", "gpt-5.4", "gpt-5.4-pro", "muse-spark-1.3", "gemini-3.7-flash",
               "claude-opus-4.7", "claude-haiku-5-5", "muse-wonder", "gpt-5.6-terra"]),
        ("C", ["glm-5.3", "gemini-3.8-flash", "deepseek-v4.1-flash", "big fat fish v4.1-flash",
               "gpt-5.2", "claude-opus-4.6", "claude-sonnet-5", "deepseek-v4-pro",
               "deepseek-v4-pro-max-high", "qwen3.7-max", "gemini-3.5-flash", "kimi-k3",
               "tencent-hunyuan-hy", "deepseek-flash", "hy4-preview"]),
        ("U", ["gpt-5.4-mini", "o3", "deepseek-r1", "gpt-4o-mini", "unknown", "unlisted-model",
               "claude-haiku-4-5", "gemini-2.5-flash", "qwen3-max-high", "claude-opus-4.5",
               "deepseek-v4-flash", "gemini-3.1-pro", "gemini-3-pro",
               "gpt-6-astra-pro", "deepseek-v4.1-flash-free"]),
    ]:
        for model in models:
            result = classify_model(model)
            assert result["model_id"] == model and result["tier"] == tier, model
            assert result["rank"] == "UCBAS".index(tier)
            assert result["benchmark_sources"] == [
                "FrontierMath v2 Tiers 1-3 (Epoch AI, 2026-11-27)",
                "MathArena expected performance (ETH Zurich, 2026-12-01)",
                "Artificial Analysis HLE-Diamond (2026-12-02)",
            ]
    assert classify_model("Google/Gemini_Neon-medium")["canonical_model"] == "gemini-4-neon"
    assert classify_model("tencent-hunyuan-hy")["canonical_model"] == "hy4"
    # The rubric floor is a hard boundary: 59.6% on FrontierMath stays U.
    assert classify_model("gemini-3.1-pro")["tier"] == "U"


def test_unknown_variants_cannot_inherit_a_stronger_tier():
    for model in ["gpt-6.2-astra-mini", "gpt-6.2-astra-preview", "gemini-4-neon-lite", "claude-opus-5-5-turbo",
                  "claude-opus-4-8-mini", "gpt-6.1-sol-turbo", "deepseek-v4-pro-max-mini", "kimi-k3-mini",
                  "gpt-6.1-terra-x", "gpt-6-astra-pro", "deepseek-v4.1-flash-free"]:
        assert classify_model(model)["tier"] == "U", model
    for model, tier in [("deepseek-flash-preview", "C"), ("kimi-k3.1-pro-preview", "B"), ("hy4-preview", "C")]:
        assert classify_model(model)["tier"] == tier, model
    for model, tier in [("claude-opus-5-5", "S"), ("claude-opus-5", "A"), ("deepseek-v4-pro", "C"),
                        ("claude-opus-4-8", "B")]:
        assert classify_model(model)["tier"] == tier, model


def test_override_keys_keep_their_variant_scope():
    overrides = validate_tier_overrides({"qwen*-max": "S", "claude-*-max": "A"})
    assert overrides == {"qwen*-max": "S", "claude-*-max": "A"}
    assert classify_model("qwen4-max", overrides)["tier"] == "S"
    assert classify_model("deepseek-v4-pro", overrides)["tier"] == "C"
    assert classify_model("claude-opus-4-8", overrides)["tier"] == "B"
    assert classify_model("claude-opus-5", overrides)["tier"] == "A"
    # An exact key carrying an effort suffix is unreachable, because model_id canonicalization strips
    # it, so it is rejected instead of silently doing nothing while the catalog lists it as S.
    with pytest.raises(ValueError, match="canonical model name"):
        validate_tier_overrides({"gpt-6.2-astra-high": "C"})
    assert classify_model("gpt-6.2-astra")["tier"] == "S"


def test_host_overrides_cli_and_unknown_distance(tmp_path, monkeypatch, capsys):
    file = tmp_path / "tiers.json"
    for content in ['[]', '{"":"S"}', '{"x":"U"}', '{"x":2}', '{"bad[":"B"}',
        '{"x":"B","x":"A"}', '{"gemini-neon":"C","gemini-4-neon":"S"}']:
        with case_context(content=content):
            file.write_text(content, encoding="utf-8")
            with pytest.raises(ValueError):
                load_tier_overrides(file)
    file.write_text('{"lab-*":"B","LAB_PRO":"A","gemini-neon":"C","o4-mini":"S"}', encoding="utf-8")
    monkeypatch.setenv("PROOFMESH_MODEL_TIERS_FILE", str(file))
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        assert svc.get_model_tiers("lab-pro")["classification"]["tier"] == "A"
        assert "gemini-4-neon" in svc.get_model_tiers()["tiers"]["C"]["models"]
        svc.create_task(**task("private"))
        svc.set_node_routing("privateRoot", min_tier="A")
        assert svc.get_dispatch_queue(model_id="lab-slow")["blocked_by_min_tier"] == 1
        assert svc.claim_next_node("tester", model_id="lab-pro")["model_tier"] == "A"
    assert cli.main(["tiers", "--json"]) == 0
    assert "o4-mini" in json.loads(capsys.readouterr().out)["tiers"]["S"]["models"]
    assert cli.main(["tiers", "lab-pro", "lab-slow", "--model-tiers-file", str(file), "--json"]) == 0
    assert [item["tier"] for item in json.loads(capsys.readouterr().out)] == ["A", "B"]
    assert cli.main(["tiers", "lab-pro"]) == 0 and "[A] lab-pro" in capsys.readouterr().out
    assert [tier_distance("U", d) for d in ("hard", "normal", "chore")] == [2, 0, 0]
    assert tier_distance("U", "chore", "A") == 2
    assert tier_distance("C", "hard", "C") == 0


def test_dispatch_order_and_eligibility(service):
    children = [dict(node_id="normalStep", statement="True"),
                dict(node_id="hardStep", statement="True", difficulty="hard", min_tier="A"),
                dict(node_id="choreStep", statement="True", difficulty="chore")]
    service.create_task(**task("tree"), child_specs=children, glue_proof="by exact normalStep")
    service.set_node_routing("choreStep", min_tier="C")
    with pytest.raises(PermissionError, match="node requires model tier >= C"):
        service.claim_node("choreStep", "old", model_id="gpt-5.4-mini")
    frontier = "gpt-6.2-astra"
    flash = "deepseek-flash"
    queue = service.get_dispatch_queue(model_id=flash)
    assert [n["node_id"] for n in queue["queue"]] == ["choreStep", "normalStep"]
    assert queue["caller_tier"] == "C" and queue["blocked_by_min_tier"] == 1
    assert queue["queue"][0]["tier_distance"] == 0
    claim = service.claim_next_node("s", model_id=frontier)
    assert claim["node_id"] == "hardStep"
    assert claim["dispatch_reason"]["caller_tier"] == "S"
    assert [claim[k] for k in ("model_tier", "node_difficulty", "node_min_tier", "tier_distance")] == ["S", "hard", "A", 0]
    assert service.claim_next_node("c", model_id=flash)["node_id"] == "choreStep"
    service.claim_next_node("next", model_id=flash)
    service.force_release_node("hardStep")
    assert service.claim_next_node("c", model_id=flash) == dict(dispatched=False, node_id=None,
        reason="no eligible open nodes for model tier", caller_tier="C", blocked_by_min_tier=1)
    with pytest.raises(PermissionError, match="node requires model tier >= A"):
        service.claim_node("hardStep", "c", model_id=flash)
    with authenticated_as("planner", "ops"):
        service.claim_node("hardStep", "ops", model_id=flash)
    service.force_release_node("choreStep")
    assert service.claim_next_node("s", model_id=frontier)["node_id"] == "choreStep"


def test_replan_refinement_and_routing(service):
    service.create_task(**task("tree"))
    child = dict(node_id="split", statement="True", preferred_tier="B", min_tier="C")
    service.replan_node("treeRoot", child_specs=[child], glue_proof="by exact split")
    [row] = service.list_open_nodes("tree")
    assert (row["difficulty"], row["preferred_tier"], row["min_tier"]) == ("normal", "B", "C")
    service.claim_node("split", "p", model_id="qwen4-max")
    kids = [dict(node_id="leftSide", statement="True", difficulty="chore", min_tier="S"),
            dict(node_id="rightSide", statement="True", preferred_tier="C")]
    with authenticated_as("prover", "p"):
        with pytest.raises(PermissionError):
            service.submit_refinement("split", "p", kids, "by exact leftSide")
        del kids[0]["min_tier"]
        assert service.submit_refinement("split", "p", kids, "by exact leftSide")["ok"]
    left, right = service.list_open_nodes("tree")
    assert left["difficulty"] == "chore" and right["preferred_tier"] == "C"
    for field in ("difficulty", "min_tier", "preferred_tier"):
        with pytest.raises(ValueError, match=field):
            service.set_node_routing("leftSide", **{field: "U"})


def test_prover_refinement_inherits_parent_floor_only_for_hard_children(service):
    with authenticated_as("planner", "owner"):
        service.create_task(**task("tree", owner_planner="owner"))
        service.set_node_routing("treeRoot", difficulty="hard", min_tier="A")
    children = [dict(node_id=name, statement="True", difficulty=name)
                for name in ("hard", "normal", "chore")]
    with authenticated_as("prover", "member"):
        service.claim_node("treeRoot", "member", model_id="gpt-6.2-astra")
        assert service.submit_refinement("treeRoot", "member", children, "by exact hard")["ok"]
    floors = {node["node_id"]: node["min_tier"] for node in service.list_open_nodes("tree")}
    assert floors == {"hard": "A", "normal": None, "chore": None}
    with authenticated_as("prover", "member"), pytest.raises(PermissionError, match="tier >= A"):
        service.claim_node("hard", "member", model_id="deepseek-flash")
    with authenticated_as("planner", "owner"):
        assert service.set_node_routing("hard", min_tier="B")["min_tier"] == "B"
        assert service.set_node_routing("hard", min_tier=None)["min_tier"] is None


def test_transport_roles_public_tiers_and_live(service, monkeypatch, capsys):
    keys, tokens = roster(owner="planner", other="planner", bob="prover", worker="verifier", ops="admin")
    tiers = "/api/models/tiers?model_id=deepseek-flash"
    route = "/api/tasks/tree/nodes/treeRoot/routing"
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "0")
    with team_server(service, tokens) as base:
        assert request(base, tiers)[0] == 401
        for token in keys.values():
            status, result = request(base, tiers, token=token)
            assert status == 200 and result["classification"]["tier"] == "C"
        success(base, keys["owner"], "create_task", **task("tree"))
        for member in ("other", "bob", "worker"):
            assert request(base, route, {"difficulty": "hard"}, keys[member])[0] == 403
        assert request(base, route.replace("/tree/", "/wrong/"), {}, keys["owner"])[0] == 404
        success(base, keys["owner"], "set_node_routing", node_id="treeRoot", min_tier="A", preferred_tier="S")
        status, result = request(base, route, {"difficulty": "hard"}, keys["owner"])
        assert status == 200 and result == dict(node_id="treeRoot", difficulty="hard", min_tier="A", preferred_tier="S")
        assert request(base, "/api/dispatch/queue?model_id=deepseek-flash", token=keys["bob"])[1]["blocked_by_min_tier"] == 1
        assert call(base, keys["bob"], "claim_node", node_id="treeRoot", agent_id="bob", model_id="deepseek-flash")[
            "error"]["code"] == -32003
        assert success(base, keys["bob"], "get_model_tiers", model_id="o3")["classification"]["tier"] == "U"
        status, result = request(base, route, {"min_tier": "", "preferred_tier": None}, keys["ops"])
        assert status == 200 and result["min_tier"] is result["preferred_tier"] is None
        success(base, keys["bob"], "claim_node", node_id="treeRoot", agent_id="bob", model_id="deepseek-flash")
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    with team_server(service, tokens) as base:
        assert request(base, tiers)[1]["classification"]["tier"] == "C"
        assert cli.main(["tiers", "o3", "deepseek-flash", "--url", base, "--json"]) == 0
        assert [r["tier"] for r in json.loads(capsys.readouterr().out)] == ["U", "C"]
        _, live = request(base, "/api/cluster/live")
        assert live["online"]["provers"]["members"][0]["model_tier"] == "C"
        assert live["leaderboards"]["models"][0]["model_tier"] == "C"
        assert live["model_tiers_summary"]["labels"]["S"] == "frontier"
        assert keys["bob"] not in json.dumps(request(base, "/api/models/tiers?model_id=" + keys["bob"]))


def test_upgrade_existing_v24_nodes(tmp_path):
    path = tmp_path / "v24.sqlite"
    with closing(ProofMeshDB(path)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(**task("existing", count=2))
        svc.claim_node("existing0", "p", model_id="o3")
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("DROP TABLE replan_proposals")
        for field in ("difficulty", "min_tier", "preferred_tier", "replan_count"):
            conn.execute(f"ALTER TABLE nodes DROP COLUMN {field}")
        conn.commit()
    for _ in range(2):
        with closing(ProofMeshDB(path)) as db:
            svc = ProofMeshService(db, Verifier("mock"))
            overview = svc.get_task_overview("existing")
            nodes = overview["nodes"]
            assert nodes[0]["replan_count"] == 0 and overview["pending_proposals"] == []
            assert all((n["difficulty"], n["min_tier"], n["preferred_tier"]) == ("normal", None, None) for n in nodes)
            assert nodes[1]["status"] == "LEASED" and nodes[1]["claimed_by"] == "p"
            assert svc.get_dispatch_queue()["queue"][0]["node_id"] == "existing1"


def test_serve_explicit_override_wins(tmp_path, monkeypatch):
    from unittest.mock import patch

    tiers = tmp_path / "custom.json"
    tiers.write_text('{"cluster-model":"S"}', encoding="utf-8")
    monkeypatch.setenv("PROOFMESH_MODEL_TIERS_FILE", str(tmp_path / "absent"))
    with patch.object(server.ProofMeshHTTPServer, "serve_forever", autospec=True) as serve:
        def check(host):
            assert host.service.get_model_tiers("cluster-model")["classification"]["tier"] == "S"

        serve.side_effect = check
        assert cli.main(["serve", "--port", "0", "--db", ":memory:", "--verifier-backend", "mock",
                         "--model-tiers-file", str(tiers)]) is None
        serve.assert_called_once()


def test_refinement_checks_planner_ownership_after_compile(service, monkeypatch):
    service.create_task(**task("tree", owner_planner="owner", co_planners=["helper"]))
    service.claim_node("treeRoot", "helper")
    verify = service.verifier.verify

    def verify_after_removal(*args, **kwargs):
        with authenticated_as("planner", "owner"):
            service.update_task_policy("tree", co_planners=[])
        return verify(*args, **kwargs)

    monkeypatch.setattr(service.verifier, "verify", verify_after_removal)
    with authenticated_as("planner", "helper"), pytest.raises(PermissionError):
        service.submit_refinement("treeRoot", "helper",
                                  [dict(node_id="left", statement="True", min_tier="A"),
                                   dict(node_id="right", statement="True")], "by exact left")
    [root] = service.get_task_overview("tree")["nodes"]
    assert root["status"] == "LEASED"
