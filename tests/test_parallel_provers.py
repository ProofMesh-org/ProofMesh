"""Exercise the dashboard contract, real HTTP claims, independent local processes, and stdio attachment."""

import json
import time
from concurrent.futures import ThreadPoolExecutor


from proofmesh.instances import HANDOFF_COOLDOWN, HEARTBEAT_TTL
from test_v23_invites_and_hot_tokens import API, Connection
from suite_helpers import mock_service
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


def test_member_slots_and_quota(tmp_path):
    with mock_service(tmp_path / "test.db") as svc:
        keys, tokens = roster(owner="prover", other="prover", compiler="verifier")
        for i in range(6):
            svc.create_task(**task("Toy" + str(i)))
        with team_server(svc, tokens) as base:
            owner = Connection(base, keys["owner"])
            assert request(base, API)[0] == 401
            assert request(base, API, token=keys["compiler"])[0] == 403
            assert owner.request(API)["desired_count"] == 1
            for bad in (True, 1.5, -1, 33):
                assert request(base, API, {"count": bad}, owner.token)[0] == 400
            five = owner.request(API, {"count": 5})
            assert five == owner.request(API, {"count": 5})
            assert five["lease_limit"] == 4 and all(a["status"] == "offline" for a in five["agents"])
            assert Connection(base, keys["other"]).request(API)["desired_count"] == 1
            with ThreadPoolExecutor(2) as pool:
                race = list(pool.map(lambda _: request(base, API + "/attach", {"slot": 1}, owner.token), range(2)))
            assert sorted(status for status, _ in race) == [201, 409]
            sessions = [next(data for status, data in race if status == 201)]
            sessions.extend(owner.request(API + "/attach", {"slot": n}) for n in range(2, 6))
            assert all(a["status"] == "idle" for a in owner.request(API)["agents"])
            with ThreadPoolExecutor(5) as pool:
                replies = list(pool.map(lambda s: call(base, s["token"], "claim_next_node", model_id="gpt-5.4")["result"], sessions))
            held = [json.loads(r["content"][0]["text"])["node_id"] for r in replies if not r["isError"]]
            assert len(held) == len(set(held)) == 4
            assert [r["content"][0]["text"] for r in replies if r["isError"]] == ["active lease limit reached for member"]
            agents = owner.request(API)["agents"]
            i = next(i for i, row in enumerate(agents) if row["status"] == "working")
            current = sessions[i]
            node = agents[i]["node_id"]
            assert "already has a task" in call(base, current["token"], "claim_next_node", model_id="gpt-5.4")["result"]["content"][0]["text"]
            assert request(base, API, {"count": 0}, current["token"])[0] == 403
            assert call(base, current["token"], "renew_lease", node_id=node,
                        agent_id=sessions[(i + 1) % 5]["agent_id"])["error"]["code"] == -32003
            owner.request(API, {"stop": [i + 1]})
            success(base, current["token"], "renew_lease", node_id=node)
            success(base, current["token"], "save_checkpoint", node_id=node, note="toy handoff", release=True)
            assert "stopping" in call(base, current["token"], "claim_next_node", model_id="gpt-5.4")["result"]["content"][0]["text"]
            assert Connection(base, current["token"]).request(API + "/heartbeat", {})["stop"]
            assert owner.request(API)["agents"][i]["status"] == "offline"
            assert len([a for a in owner.request(API)["agents"] if a["status"] == "working"]) == 3


def test_provider_checkpoint_handoff_is_per_instance_and_node(tmp_path):
    with mock_service(tmp_path / "handoff.db") as svc:
        svc.create_task(**task("First"))
        keys, tokens = roster(owner="planner")
        with team_server(svc, tokens) as base:
            owner = Connection(base, keys["owner"])
            owner.request(API, {"count": 2})
            first, peer = (owner.request(API + "/attach", {"slot": slot}) for slot in (1, 2))

            def next_node(instance):
                result = success(base, instance["token"], "claim_next_node", model_id="gpt-5.4")
                return result if result["dispatched"] else None

            def handoff(instance):
                success(base, instance["token"], "save_checkpoint", node_id="FirstRoot", note="try induction", release=True)

            assert next_node(first)["node_id"] == "FirstRoot"
            handoff(first)
            assert next_node(first) is None
            direct = call(base, first["token"], "claim_node", node_id="FirstRoot", model_id="gpt-5.4")
            assert "recently handed off" in direct["result"]["content"][0]["text"]
            assert next_node(peer)["node_id"] == "FirstRoot"
            handoff(peer)
            assert next_node(first) is None and next_node(peer) is None
            svc.create_task(**task("Second"))
            assert next_node(first)["node_id"] == "SecondRoot"
            with svc.db.transaction() as conn:
                conn.execute("UPDATE contribution_sessions SET ended_at=ended_at-? WHERE agent_id=? AND outcome='CHECKPOINT'",
                             (HANDOFF_COOLDOWN, peer["agent_id"]))
            assert next_node(peer)["node_id"] == "FirstRoot"


def test_stale_attachment_and_revocation(tmp_path):
    with mock_service(tmp_path / "test.db") as svc, team_server(svc) as base:
        svc.create_task(**task("Toy"))
        invite = svc.create_invite(role="prover")
        _, member = request(base, "/api/invites/redeem", {"code": invite["code"], "member_id": "ada"})
        owner = Connection(base, member["token"])
        first = owner.request(API + "/attach", {"slot": 1})
        success(base, first["token"], "claim_next_node", model_id="gpt-5.4")
        success(base, first["token"], "save_checkpoint", node_id="ToyRoot", note="keep my checkpoint")
        with svc.db.transaction() as conn:
            conn.execute("UPDATE prover_instances SET last_seen_at=?", (time.time() - HEARTBEAT_TTL - 1,))
        assert owner.request(API)["agents"][0]["status"] == "offline"
        new = owner.request(API + "/attach", {"slot": 1})
        assert new["agent_id"] == first["agent_id"] and new["token"] != first["token"]
        assert request(base, API + "/heartbeat", {}, first["token"])[0] == 401
        claim = success(base, new["token"], "claim_next_node", model_id="gpt-5.4")
        assert "keep my checkpoint" in claim["draft_checkpoint"]["note"]
        svc.revoke_member_token(member["token_id"])
        assert request(base, API + "/heartbeat", {}, new["token"])[0] == 401
        with svc.db.transaction(write=False) as conn:
            assert conn.execute("SELECT status FROM nodes WHERE node_id='ToyRoot'").fetchone()[0] == "OPEN"


def test_member_device_activity_and_access_revocation(tmp_path):
    from proofmesh.demo_task import seed_demo
    with mock_service(tmp_path / "devices.db") as svc:
        seed_demo(svc)
        keys, tokens = roster(owner="prover", other="prover")
        with team_server(svc, tokens) as base:
            owner = Connection(base, keys["owner"])
            agent = owner.request(API + "/attach", {"slot": 1})
            success(base, agent["token"], "claim_node", node_id="sub_1", model_id="gpt-5.4")
            success(base, agent["token"], "submit_proof", node_id="sub_1", proof_body="by decide")
            success(base, agent["token"], "claim_node", node_id="sub_2", model_id="gpt-5.4")
            detail = owner.request(API + "?activity=1")
            assert detail["solved_hour"] == detail["online_count"] == 1
            row = detail["agents"][0]
            assert row["status"] == "working" and row["node_id"] == "sub_2"
            revoke = {k: row[k] for k in ("access_id", "agent_id")}
            assert request(base, API + "/revoke", revoke, keys["other"])[0] == 404
            assert request(base, API + "/revoke", revoke, agent["token"])[0] == 403
            assert request(base, API + "/revoke", {**revoke, "access_id": "stale"}, owner.token)[0] == 409
            owner.request(API + "/revoke", revoke)
            assert request(base, API + "/heartbeat", {}, agent["token"])[0] == 401
            assert request(base, API + "/attach", {"slot": 1}, owner.token)[0] == 409
            detail = owner.request(API + "?activity=1")
            assert detail["online_count"] == detail["active_leases"] == 0
            assert detail["solved_hour"] == 1 and not detail["agents"][0]["enabled"]
            with svc.db.transaction() as conn:
                conn.execute("UPDATE contribution_sessions SET ended_at=ended_at-3601 WHERE outcome='VERIFIED'")
            assert owner.request(API + "?activity=1")["solved_hour"] == 0
