"""Ordinary candidate review, immutable revisions and exhausted exploration orders."""

import json
import os
import subprocess
import sys

import pytest

from proofmesh.service import authenticated_as
from suite_helpers import mock_service
from test_exploration import candidate, claim, orders, setup_task
from test_mcp_and_merger import rpc
from test_skeleton import real_service
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request
from test_v28_p0_security_2_4 import peer_value


def inbox(svc, **options):
    return svc.list_exploration("toy", decisions_only=True, **options)["decisions"]


def test_candidate_inbox_revision_and_real_adoption(real_service):
    svc = real_service
    keys, tokens = roster(lead="planner", co="planner", admin="admin", alice="prover")
    with team_server(svc, tokens) as base:
        success(base, keys["lead"], "create_task", **task("toy", co_planners=["co"]))
        success(base, keys["admin"], "update_task_policy", task_id="toy", exploration_enabled=True)
        wid, other = orders(svc, ["Split the proof", "Try an estimate"])
        lease = success(base, keys["alice"], "claim_exploration", work_id=wid, agent_id="alice:agent", model_id="gpt-5.4")
        with authenticated_as("prover", "alice"):
            initial = svc.submit_exploration_candidate(
                wid, "alice:agent", lease["epoch"], "First version", [{"node_id": "child", "statement": "True"}],
                "by exact Nat.zero")["candidate_id"]
        claim(svc, "alice", other)
        with authenticated_as("prover", "alice"):
            report = svc.publish_exploration(other, "alice:agent", 1, "missing estimate", obstacle="gap")
        review = dict(work_id=wid, candidate_id=initial, action="return", review_note="Repair the glue")
        for who in ("alice", "co"):
            assert call(base, keys[who], "review_exploration_candidate", **review, agent_id=who)["error"]["code"] == -32003
        with authenticated_as("planner", "lead"):
            first, = inbox(svc, limit=1)
            assert first["candidate_id"] == initial < first["first_event"]
            assert first["kind"] == "candidate" and first["work_id"] == wid
            assert "First version" in first["rationale"]
            assert inbox(svc, since_id=first["first_event"], limit=1)[0]["decision_id"] == report["decision_id"]
            assert svc.get_task_overview("toy")["exploration"]["pending_decisions"] == 2
        adopt = f"/api/admin/explorations/{wid}/candidates/"
        status, _ = request(base, adopt + f"{initial}/adopt", {}, token=keys["admin"])
        assert status == 400
        with authenticated_as("planner", "lead"):
            events = svc.list_exploration(work_id=wid)["events"]
            failed = next(event for event in events if event["event_id"] == initial)
            first_failure = peer_value(failed["last_failure"])
            assert first_failure.strip()
        reply = success(base, keys["lead"], "review_exploration_candidate", **review, agent_id="lead")
        assert reply["status"] == "OPEN"
        assert call(base, keys["lead"], "review_exploration_candidate", **review, agent_id="lead")["result"]["isError"]
        scoped = lease["delegation_token"]
        reports = success(base, scoped, "list_exploration", work_id=wid)["results"]
        assert [r["kind"] for r in reports] == ["adoption_failed", "candidate_returned"]
        assert all(r["candidate_id"] == initial for r in reports)
        assert "Repair the glue" in reports[-1]["resolution"]
        success(base, scoped, "publish_exploration", work_id=wid, agent_id="alice:agent",
                epoch=lease["epoch"], content="ready to revise", category="handoff")
        new_lease = claim(svc, "alice", wid)
        assert new_lease["epoch"] > lease["epoch"]
        assert request(base, adopt + f"{initial}/adopt", {}, token=keys["admin"])[0] == 400
        with authenticated_as("prover", "alice"):
            new = svc.submit_exploration_candidate(wid, "alice:agent", new_lease["epoch"], "Fixed glue",
                [{"node_id": "child", "statement": "True"}], "by exact child")["candidate_id"]
        assert request(base, adopt + f"{initial}/adopt", {}, token=keys["admin"])[0] == 400
        assert request(base, adopt + f"{new}/adopt", {}, token=keys["admin"])[0] == 200
        assert not success(base, scoped, "list_exploration", work_id=wid,
                           since_id=reply["event_id"])["results"]
        with authenticated_as("planner", "lead"):
            events = {e["event_id"]: e for e in svc.list_exploration(work_id=wid)["events"]}
            assert peer_value(events[initial]["last_failure"]) == first_failure
            assert "Nat.zero" in events[initial]["candidate"]
            assert events[reply["event_id"]]["source_event"] == initial
            assert events[new]["source_event"] == reply["event_id"]
            assert any(e["kind"] == "adopted" and e["source_event"] == new for e in events.values())
            assert all(d.get("kind") != "candidate" for d in inbox(svc))
            assert len(svc.get_task_overview("toy")["nodes"]) == 2


def test_rejection_while_candidate_compiles(real_service, monkeypatch):
    svc = real_service
    setup_task(svc)
    wid, = orders(svc, ["Split"])
    cid = candidate(svc, "alice", wid, "child")
    verify = svc.verifier.verify

    def reject_while_compiling(*args, **kwargs):
        result = verify(*args, **kwargs)
        assert result.ok and result.compiler_checked
        assert svc.review_exploration_candidate(wid, "lead:review", cid, "reject", "Different route")["status"] == "REJECTED"
        return result

    monkeypatch.setattr(svc.verifier, "verify", reject_while_compiling)
    with authenticated_as("planner", "lead"):
        with pytest.raises(ValueError, match="current candidate"):
            svc.apply_exploration_candidate(wid, "lead:main", cid)
        assert not inbox(svc)
        assert len(svc.get_task_overview("toy")["nodes"]) == 1


def test_over_budget_handoff_and_return_keep_original_orders(tmp_path):
    with mock_service(tmp_path / "budget.db") as svc:
        setup_task(svc)
        handed, returned = orders(svc, ["handoff", "revise"], token_budget=20)
        claim(svc, "alice", handed)
        claim(svc, "alice", returned)
        with authenticated_as("prover", "alice"):
            svc.publish_exploration(handed, "alice:agent", 1, "first part", tokens_used=8)
            svc.publish_exploration(handed, "alice:agent", 1, "finished shift", category="handoff", tokens_used=12)
            with svc.db.transaction(write=False) as conn:
                status = conn.execute("SELECT status FROM explorations WHERE work_id=?", (handed,)).fetchone()[0]
                assert status == "OPEN"
            svc.publish_exploration(returned, "alice:agent", 1, "spent budget", tokens_used=20)
            cid = svc.submit_exploration_candidate(returned, "alice:agent", 1, "draft",
                [{"node_id":"child","statement":"True"}], "by exact child")["candidate_id"]
        with authenticated_as("planner", "lead"):
            assert svc.review_exploration_candidate(returned, "lead:main", cid, "return", "Revise")["status"] == "OPEN"
            assert {w["status"] for w in svc.list_exploration("toy")["orders"]} == {"OPEN"}
        second = orders(svc, ["handoff", "revise"], token_budget=40)
        assert second == [handed, returned]
        assert orders(svc, ["handoff", "revise"], token_budget=40) == second
        assert claim(svc, "alice", handed)["epoch"] == 2
        assert claim(svc, "bob", returned)["epoch"] == 2


def test_formal_grant_expiry_allows_explicit_new_order(tmp_path):
    with mock_service(tmp_path / "grant.db") as svc:
        setup_task(svc)
        svc.redeem_invite(svc.create_invite()["code"], "alice")
        options = dict(assigned_to="alice", operations=["guide"])
        wid, = orders(svc, ["guide"], **options)
        with svc.db.transaction() as conn:
            conn.execute("UPDATE explorations SET created_at=0 WHERE work_id=?", (wid,))
        with authenticated_as("prover", "alice"):
            assert svc.list_exploration(work_id=wid)["orders"][0]["status"] == "GRANT_EXPIRED"
            with pytest.raises(ValueError, match="expired"):
                svc.claim_exploration(wid, "alice:agent", model_id="gpt-5.4")
        new, = orders(svc, ["guide"], **options)
        assert new != wid
        assert claim(svc, "alice", new)["epoch"] == 1


@pytest.mark.parametrize("operations", [["adopt"], ["adopt", "route"]])
def test_researcher_cannot_adopt_tier_restricted_children(tmp_path, operations):
    with mock_service(tmp_path / "adopt.db") as svc:
        setup_task(svc)
        svc.redeem_invite(svc.create_invite()["code"], "alice")
        wid, = orders(svc, ["Split"], assigned_to="alice", operations=operations)
        lease = claim(svc, "alice", wid)
        with authenticated_as("prover", "alice"):
            cid = svc.submit_exploration_candidate(wid, "alice:agent", lease["epoch"], "Split",
                [{"node_id": "child", "statement": "True", "min_tier": "A"}], "by exact child")["candidate_id"]
            with pytest.raises(PermissionError):
                svc.apply_exploration_candidate(wid, "alice:agent", cid, epoch=lease["epoch"])
        root, = svc.get_task_overview("toy")["nodes"]
        assert (root["node_id"], root["version"], root["status"]) == ("toyRoot", 1, "OPEN")


def test_restricted_candidate_rechecks_manager_after_lean(real_service, monkeypatch):
    svc = real_service
    keys, tokens = roster(lead="planner", co="planner", admin="admin")
    with team_server(svc, tokens) as base:
        success(base, keys["lead"], "create_task", **task("toy", co_planners=["co"]))
        success(base, keys["admin"], "update_task_policy", task_id="toy", exploration_enabled=True)
        wid, = orders(svc, ["Split"], assigned_to="co", operations=["adopt", "route"])
        with authenticated_as("planner", "co"):
            epoch = svc.claim_exploration(wid, "co:agent", model_id="gpt-5.4")["epoch"]
            cid = svc.submit_exploration_candidate(wid, "co:agent", epoch, "Split",
                [{"node_id": "child", "statement": "True", "min_tier": "A"}], "by exact child")["candidate_id"]
            verify = svc.verifier.verify

            def remove_manager_during_compile(*args, **kwargs):
                result = verify(*args, **kwargs)
                assert result.ok and result.compiler_checked
                with authenticated_as("planner", "lead"):
                    svc.update_task_policy("toy", co_planners=[])
                return result

            monkeypatch.setattr(svc.verifier, "verify", remove_manager_during_compile)
            with pytest.raises(PermissionError, match="task belongs to another planner"):
                svc.apply_exploration_candidate(wid, "co:agent", cid, epoch=epoch)
        root, = svc.get_task_overview("toy")["nodes"]
        assert (root["node_id"], root["version"], root["status"]) == ("toyRoot", 1, "OPEN")


@pytest.mark.parametrize("used", [3, 10])
def test_executor_handoff_leaves_candidate_for_owner(real_service, used):
    svc = real_service
    setup_task(svc)
    svc.redeem_invite(svc.create_invite()["code"], "alice")
    wid, = orders(svc, ["First split"], assigned_to="alice", operations=["adopt"], token_budget=10)
    epoch = claim(svc, "alice", wid)["epoch"]
    with authenticated_as("prover", "alice"):
        cid = svc.submit_exploration_candidate(wid, "alice:agent", epoch, "Split",
                                               [{"node_id": "child", "statement": "True"}], "by exact child")["candidate_id"]
        svc.publish_exploration(wid, "alice:agent", epoch, "Review my draft", category="handoff", tokens_used=used)
    with svc.db.transaction(write=False) as conn:
        row = conn.execute("SELECT status,tokens_used FROM explorations WHERE work_id=?", (wid,)).fetchone()
        assert tuple(row) == ("CANDIDATE", used)
    with authenticated_as("planner", "lead"):
        assert [item["candidate_id"] for item in inbox(svc)] == [cid]
        assert svc.get_task_overview("toy")["exploration"]["pending_decisions"] == 1
        # Old hosts stored these two states on handoff while the candidate remained unreviewed.
        with svc.db.transaction() as conn:
            conn.execute("UPDATE explorations SET status=? WHERE work_id=?",
                         ("BUDGET_EXHAUSTED" if used == 10 else "OPEN", wid))
        assert [item["candidate_id"] for item in inbox(svc)] == [cid]
        if used == 10:
            assert svc.review_exploration_candidate(wid, "lead:main", cid, "return", "Revise")["status"] == "OPEN"
        else:
            assert svc.apply_exploration_candidate(wid, "lead:main", cid)["adopted_candidate"] == cid


def test_shutdown_archives_legacy_exhausted_candidate(tmp_path):
    with mock_service(tmp_path / "archive.db") as svc:
        svc.redeem_invite(svc.create_invite(role="planner")["code"], "lead", roles=["planner"])
        setup_task(svc)
        svc.redeem_invite(svc.create_invite()["code"], "alice")
        draft, empty = orders(svc, ["Suggest a split", "Try a bound"], assigned_to="alice",
                              operations=["adopt"], token_budget=10)
        for wid in (empty, draft):
            epoch = claim(svc, "alice", wid)["epoch"]
            with authenticated_as("prover", "alice"):
                if wid == draft:
                    cid = svc.submit_exploration_candidate(wid, "alice:agent", epoch, "Split",
                        [{"node_id": "child", "statement": "True"}], "by exact child")["candidate_id"]
                svc.publish_exploration(wid, "alice:agent", epoch, "End shift", category="handoff", tokens_used=10)
        with svc.db.transaction() as conn:
            # Older hosts recorded a spent budget even when the handoff included a pending draft.
            conn.execute("UPDATE explorations SET status='BUDGET_EXHAUSTED' WHERE work_id IN (?,?)", (draft, empty))
        with authenticated_as("planner", "lead"):
            assert [item["candidate_id"] for item in inbox(svc)] == [cid]
            assert svc.get_task_overview("toy")["exploration"]["pending_decisions"] == 1
            assert next(e for e in svc.list_exploration(work_id=draft)["events"]
                        if e["event_id"] == cid)["current_candidate"]
        with authenticated_as("admin", "admin"):
            svc.update_task_policy("toy", exploration_enabled=False)
            svc.update_task_policy("toy", exploration_enabled=True)
        with authenticated_as("planner", "lead"):
            assert inbox(svc) == []
            assert svc.get_task_overview("toy")["exploration"]["pending_decisions"] == 0
            archived = svc.list_exploration(work_id=draft)
            assert archived["orders"][0]["status"] == "STOPPED"
            assert [e["epoch"] for e in archived["events"] if e["kind"] == "stopped"] == [epoch]
            old = next(e for e in archived["events"] if e["event_id"] == cid)
            assert old["candidate"] and not old["current_candidate"]
            with pytest.raises(ValueError, match="no current candidate"):
                svc.review_exploration_candidate(draft, "lead:main", cid, "return", "Please revise")
            with pytest.raises(ValueError, match="no current candidate"):
                svc.apply_exploration_candidate(draft, "lead:main", cid)
            spent = svc.list_exploration(work_id=empty)
            assert spent["orders"][0]["status"] == "STOPPED"
            assert any(e["kind"] == "stopped" for e in spent["events"])


@pytest.mark.parametrize("change", ["prove", "refine", "replan", "ancestor"])
def test_pending_candidate_tracks_frozen_descendant(real_service, change):
    svc = real_service
    with authenticated_as("planner", "lead"):
        svc.create_task(**task("toy", 2))
        svc.replan_node("toy0", child_specs=[{"node_id": "descendant", "statement": "True"}],
                        glue_proof="by exact descendant")
    with authenticated_as("admin", "admin"):
        svc.update_task_policy("toy", exploration_enabled=True)
    wid, = orders(svc, ["Split the descendant"])
    epoch = claim(svc, "alice", wid)["epoch"]
    with authenticated_as("prover", "alice"):
        cid = svc.submit_exploration_candidate(wid, "alice:agent", epoch, "Split the descendant",
            [{"node_id": "newLeaf", "statement": "True"}], "by exact newLeaf", target_node_id="descendant")["candidate_id"]
    svc.claim_node("descendant", "bob", model_id="gpt-6-sol")
    with authenticated_as("planner", "lead"):
        entry, = inbox(svc)
        assert (entry["node_id"], entry["version"], entry["candidate_id"]) == ("descendant", 1, cid)
    if change == "prove":
        svc.submit_proof("descendant", "bob", "by trivial")
    elif change == "refine":
        svc.submit_refinement("descendant", "bob", [{"node_id": "leftLeaf", "statement": "True"},
                                                    {"node_id": "rightLeaf", "statement": "True"}], "by exact leftLeaf")
    else:
        svc.force_release_node("descendant")
        with authenticated_as("planner", "lead"):
            assert [item["candidate_id"] for item in inbox(svc)] == [cid]
            if change == "ancestor":
                svc.replan_node("toy0", keep_children=["descendant"], child_specs=[], glue_proof="by exact descendant")
            else:
                svc.replan_node("descendant", child_specs=[{"node_id": "otherLeaf", "statement": "True"}],
                                glue_proof="by exact otherLeaf")
    with authenticated_as("planner", "lead"):
        assert inbox(svc) == []
        assert svc.get_task_overview("toy")["exploration"]["pending_decisions"] == 0
        board = svc.list_exploration(work_id=wid)
        assert board["orders"][0]["status"] == "SUPERSEDED"
        assert not next(entry for entry in board["events"] if entry["event_id"] == cid)["current_candidate"]
        with pytest.raises(ValueError, match="no current candidate"):
            svc.apply_exploration_candidate(wid, "lead:main", cid)
        new_work, = orders(svc, ["Split the descendant"])
        assert new_work != wid
    if change in ("prove", "refine"):
        fresh = claim(svc, "alice", new_work)
        with authenticated_as("prover", "alice"), pytest.raises(ValueError, match="already verified|replace existing branches"):
            svc.submit_exploration_candidate(new_work, "alice:agent", fresh["epoch"], "Old split",
                [{"node_id": "newLeaf", "statement": "True"}], "by exact newLeaf", target_node_id="descendant")


@pytest.mark.parametrize("winner", ["proposal", "candidate"])
def test_competing_proposal_and_research_candidate(real_service, winner):
    svc = real_service
    setup_task(svc)
    wid, = orders(svc, ["Split root"])
    cid = candidate(svc, "alice", wid, "researchLeaf")
    with authenticated_as("prover", "bob"):
        proposal = svc.propose_replan("toyRoot", "by exact proposedLeaf", "Split root",
            child_specs=[{"node_id": "proposedLeaf", "statement": "True"}])["proposal"]
    with authenticated_as("planner", "lead"):
        if winner == "proposal":
            svc.review_replan_proposal(proposal["proposal_id"], "approve", small_case="True.intro witnesses True",
                                       review_note="Accept the proposed child")
            expected = ("APPROVED", "SUPERSEDED", "proposedLeaf")
        else:
            svc.apply_exploration_candidate(wid, "lead:main", cid)
            expected = ("SUPERSEDED", "ADOPTED", "researchLeaf")
        retained, = svc.list_replan_proposals("toy")["proposals"]
        order, = svc.list_exploration(work_id=wid)["orders"]
        child, = (n for n in svc.get_task_overview("toy")["nodes"] if n["node_id"] != "toyRoot")
        assert (retained["status"], order["status"], child["node_id"]) == expected
        assert not inbox(svc)


@pytest.mark.parametrize("release", ["handoff", "expiry"])
@pytest.mark.parametrize("explicit", [True, False])
def test_executor_candidate_visible_after_inbox_cursor(tmp_path, monkeypatch, release, explicit):
    with mock_service(tmp_path / "cursor.db", lease_ttl=60) as svc:
        setup_task(svc)
        svc.redeem_invite(svc.create_invite()["code"], "alice")
        svc.exploration_approval = "none"
        draft, = orders(svc, ["Split"], assigned_to="alice", operations=["adopt"] if explicit else [])
        other, = orders(svc, ["Estimate"])
        lease = claim(svc, "alice", draft)
        claim(svc, "bob", other)
        with authenticated_as("prover", "alice"):
            proposal = svc.submit_exploration_candidate(draft, "alice:agent", 1, "Split",
                [{"node_id": "child", "statement": "True", "preferred_tier": "B"}], "by exact child")
            if not explicit:
                assert "grant required" in proposal["adoption_error"]
            cid = proposal["candidate_id"]
        with authenticated_as("prover", "bob"):
            report = svc.publish_exploration(other, "bob:agent", 1, "Need a bound", obstacle="bound")
        with authenticated_as("planner", "lead"):
            first, = inbox(svc, limit=1)
            cursor = first["first_event"]
            assert cursor == report["event_id"] > cid
        if release == "handoff":
            with authenticated_as("prover", "alice"):
                svc.publish_exploration(draft, "alice:agent", 1, "Please review", category="handoff")
        else:
            monkeypatch.setattr("time.time", lambda: lease["expires_at"] + 1)
        with authenticated_as("planner", "lead"):
            ready, = inbox(svc, since_id=cursor, limit=1)
            assert ready["candidate_id"] == cid
            assert ready["first_event"] > cursor
            repeat, = inbox(svc, since_id=cursor)
            assert repeat["first_event"] == ready["first_event"]
            assert not inbox(svc, since_id=ready["first_event"])


def test_manual_adoption_rechecks_planner_policy_after_compile(real_service, monkeypatch):
    svc = real_service
    setup_task(svc)
    wid, = orders(svc, ["Split"])
    cid = candidate(svc, "alice", wid, "child")
    keys, tokens = roster(lead="planner", ops="admin")
    with team_server(svc, tokens, planner_can_approve_replan=True) as base:
        verify = svc.verifier.verify

        def switch_policy(*args, **kwargs):
            result = verify(*args, **kwargs)
            monkeypatch.setattr(svc.verifier, "verify", verify)
            assert result.ok
            status, _ = request(base, "/api/admin/settings",
                                dict(key="exploration_approval", expected="planner", value="host"), keys["ops"])
            assert status == 200
            return result

        monkeypatch.setattr(svc.verifier, "verify", switch_policy)
        path = f"/api/admin/explorations/{wid}/candidates/{cid}/adopt"
        assert request(base, path, {}, keys["lead"])[0] == 403
        root, = svc.get_task_overview("toy")["nodes"]
        assert root["version"] == 1
        assert request(base, path, {}, keys["ops"])[0] == 200
