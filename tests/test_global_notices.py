from dataclasses import asdict
import time

import pytest

from proofmesh import broadcasts
from proofmesh.demo_task import TASK, seed_demo
from proofmesh.verifier import Verifier
from proofmesh.verifier_pool import RemoteVerifier
from test_mcp_and_merger import rpc
from test_v30_job_classes import SOURCE, SIG, claim, insert_job
from suite_helpers import mock_service
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v23_invites_and_hot_tokens import request


def test_admin_notices_and_receipts(tmp_path):
    keys, tokens = roster(lead="admin", planner="planner", gpu="verifier")
    with mock_service(tmp_path / "team.db") as service, team_server(service, tokens, public_dashboard=True) as base:
        endpoint = "/api/admin/notices"
        notice = dict(request_key="maint", body="<maintenance>")
        assert request(base, endpoint, notice, keys["planner"])[0] == 403
        status, saved = request(base, endpoint, notice, keys["lead"])
        assert status == 200
        assert request(base, endpoint, notice, keys["lead"])[1]["id"] == saved["id"]
        assert request(base, endpoint, dict(notice, body="changed"), keys["lead"])[0] == 400
        ack = dict(notice_id=saved["id"])
        assert request(base, "/api/notices/ack", ack, keys["gpu"])[0] == 400
        assert request(base, "/api/notices", token=keys["gpu"])[1]["notices"][0]["body"] == notice["body"]
        assert request(base, "/api/notices/ack", ack, keys["gpu"])[0] == 200
        assert request(base, "/api/notices?unread=1", token=keys["gpu"])[1]["notices"] == []
        assert request(base, "/api/admin/overview", token=keys["lead"])[1]["broadcasts"]["notices"][0]["acknowledged"] == 1
        for public in (False, True):
            human = dict(notice, request_key=str(public), audience="human", public=public)
            assert request(base, endpoint, human, keys["lead"])[0] == 200
        assert len(request(base, "/api/site-notices")[1]["notices"]) == 1
        assert len(request(base, "/api/site-notices", token=keys["planner"])[1]["notices"]) == 2


def test_pause_handoff_focus_resume(tmp_path):
    with mock_service(tmp_path / "focus.db") as service:
        seed_demo(service)
        service.tier_overrides = {"unknown": "A"}
        service.create_task("Conjectures.Other.Task", "True", task_id="other", root_node_id="other_root")
        service.claim_node("sub_1", "member")
        def publish(action, **options):
            with service.db.transaction() as conn:
                return broadcasts.publish(conn, "host", action, "maintenance", action=action, **options)
        deadline = time.time() + 5
        publish("pause", deadline=deadline)
        assert service.renew_lease("sub_1", "member")["lease_expires_at"] <= deadline
        assert not service.claim_next_node("other")["dispatched"]
        with pytest.raises(ValueError, match="global schedule"):
            service.claim_node("other_root", "other")
        service.save_checkpoint("sub_1", "member", note="resume here", release=True)
        publish("focus", task_id="other")
        assert not service.claim_next_node("member", task_ids=[TASK])["dispatched"]
        assert service.claim_next_node("member")["task_id"] == "other"
        assert not service.claim_next_node("member")["dispatched"]
        latest = publish("normal")
        assert service.claim_next_node("member")["task_id"] == TASK
        assert [n["id"] for n in service.list_global_notices()["notices"]] == [latest["id"]]


def test_generation_survives_restart_and_scheduled_transition(tmp_path, monkeypatch):
    path = tmp_path / "generation.db"
    now = 1_700_000_000.0
    clock = now
    monkeypatch.setattr(time, "time", lambda: clock)
    with mock_service(path) as first, first.db.transaction() as conn:
        pending = broadcasts.publish(conn, "lead", "planned", "scheduled", action="pause",
                                     starts_at=now + 10, expires_at=now + 60)
        assert broadcasts.feed(conn)["notices"][0]["id"] == pending["id"]
    with mock_service(path) as reopened, reopened.db.transaction() as conn:
        assert broadcasts.policy(conn, now)["mode"] == "normal"
        assert broadcasts.policy(conn, now + 11)["mode"] == "pause"
        assert broadcasts.policy(conn, now + 61)["mode"] == "normal"
        clock = now + 11
        resume = broadcasts.publish(conn, "lead", "cancel", "maintenance cancelled", action="normal")
        assert broadcasts.policy(conn, now + 11)["generation"] == resume["id"]
        assert all(n["id"] != pending["id"] for n in broadcasts.feed(conn)["notices"])


def test_pause_during_template_validation_blocks_writeback(tmp_path, monkeypatch):
    with mock_service(tmp_path / "race.db") as service:
        seed_demo(service)
        check = service._check_open_template
        def pause(node):
            with service.db.transaction() as conn:
                broadcasts.publish(conn, "admin", "race", "stop claiming", action="pause")
            return check(node)
        monkeypatch.setattr(service, "_check_open_template", pause)
        with pytest.raises(ValueError, match="global schedule"):
            service.claim_node("sub_1", "member", model_id="gpt-5.4")
        with service.db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM nodes WHERE node_id='sub_1'").fetchone()[0] == "OPEN"

def test_focus_and_pause_preserve_inflight_verification(tmp_path):
    with mock_service(tmp_path / "worker.db") as service:
        seed_demo(service)
        pool = RemoteVerifier(service.db, "mock")
        insert_job(service.db, "outside")
        insert_job(service.db, "target")
        with service.db.transaction() as conn:
            conn.execute("UPDATE verification_jobs SET task_id=? WHERE job_id='target'", (TASK,))
            broadcasts.publish(conn, "host", "focus", "target only", action="focus", task_id=TASK)
        job = claim(pool, "v", ("SHORT",))
        assert job["job_id"] == "target"
        assert claim(pool, "another", ("SHORT",)) is None
        with service.db.transaction() as conn:
            broadcasts.publish(conn, "host", "maintenance", "save work", action="pause")
        assert claim(pool, "another", ("SHORT",)) is None
        pool.complete_job("target", "v", job["lease_epoch"], asdict(Verifier("mock").verify(SOURCE, SIG)), trusted=True)
        with service.db.transaction() as conn:
            assert conn.execute("SELECT status FROM verification_jobs WHERE job_id='target'").fetchone()[0] == "DONE"
            broadcasts.publish(conn, "host", "resume", "reopen", action="normal")
        assert claim(pool, "another", ("SHORT",))["job_id"] == "outside"

def test_mcp_policy_and_delivery_share_http_state(tmp_path):
    keys, tokens = roster(admin="admin", planner="planner", peer="prover")
    with mock_service(tmp_path / "rpc.db") as service, team_server(service, tokens) as base:
        publish = rpc("tools/call", {"name": "publish_global_notice", "arguments": {
            "body": "maintenance", "request_key": "mcp", "action": "pause"}})
        assert request(base, "/mcp", publish, keys["planner"])[1]["error"]["code"] == -32003
        assert not request(base, "/mcp", publish, keys["admin"])[1]["result"]["isError"]
        delivery = request(base, "/mcp", rpc("ping"), keys["peer"])[1]["result"]["_meta"]["proofmesh/broadcasts"]
        ack = {"notice_id": delivery["notices"][0]["id"]}
        assert request(base, "/api/notices/ack", ack, keys["peer"])[0] == 200
        assert request(base, "/api/notices?unread=1", token=keys["peer"])[1]["notices"] == []
        assert delivery["schedule"]["mode"] == "pause"


def test_pause_caps_existing_exploration_handoff(tmp_path, monkeypatch):
    from proofmesh.exploration import HANDOFF_GRACE_SECONDS
    from proofmesh.service import authenticated_as
    from test_exploration import claim as claim_order, orders, setup_task

    with mock_service(tmp_path / "handoff.db") as service:
        setup_task(service)
        wid, = orders(service, ["First approach"])
        lease = claim_order(service, "alice", wid)
        deadline = time.time() + 2
        assert lease["expires_at"] > deadline
        with service.db.transaction() as conn:
            broadcasts.publish(conn, "admin", "pause", "maintenance", action="pause", deadline=deadline)
        monkeypatch.setattr(time, "time", lambda: deadline + HANDOFF_GRACE_SECONDS)
        with authenticated_as("prover", "alice"), pytest.raises(PermissionError, match="handoff window expired"):
            service.publish_exploration(wid, "alice:agent", lease["epoch"], "late notes", category="handoff")
