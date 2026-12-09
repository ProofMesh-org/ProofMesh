import json

import pytest

from proofmesh import device_auth
from suite_helpers import mock_service
from test_v02_ops import team_server
from test_v23_invites_and_hot_tokens import Connection, request


@pytest.fixture
def github(monkeypatch):
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_ID", "test-client")
    monkeypatch.setenv("PROOFMESH_GITHUB_CLIENT_SECRET", "fixture")
    monkeypatch.setenv("PROOFMESH_ORIGIN", "https://team.example")
    def provider(url, *, form=None, token=None):
        if url.endswith("/device/code"):
            assert form == {"client_id": "test-client"}
            return dict(user_code="ABCD-1234", device_code="fixture-device", interval=1, expires_in=900)
        if url.endswith("/access_token"):
            assert form["grant_type"] == "urn:ietf:params:oauth:grant-type:device_code"
            assert form["device_code"] == "fixture-device" and form["client_id"] == "test-client"
            return {"access_token": "fixture-github-token"}
        assert url == "https://api.github.com/user" and token == "fixture-github-token"
        return {"id": 101, "login": "demo"}
    monkeypatch.setattr(device_auth, "github_request", provider)


def test_device_enrollment_roles_rotation_and_revocation(tmp_path, github):
    from proofmesh.invites import digest
    with mock_service(tmp_path/"db") as svc, team_server(svc) as host:
        def post(path, data, auth=None):
            return request(host, "/auth/github/" + path, data, auth)
        def login():
            assert post("device/start", {})[1]["user_code"] == "ABCD-1234"
            return post("device/poll", {"device_code": "fixture-device"})[1]["setup_token"]
        enroll = login()
        assert request(host, "/api/health", token=enroll)[0] == 401
        invite = svc.create_invite()["code"]
        assert post("account", dict(member_id="worker", code=invite, roles=["prover"]), enroll)[0] == 200
        def activate(role, bearer=enroll):
            return post("device/activate", {"role": role, "name": "laptop"}, bearer)
        assert activate("admin")[0] == activate("planner")[0] == 403
        status, device = activate("prover")
        assert status == 201
        old = device["token"]
        assert request(host, "/api/health", token=old)[1]["member_id"] == "worker"
        assert activate("prover")[0] == 403
        assert post("account", {}, old)[0] == 403
        assert request(host, "/api/admin/overview", token=old)[0] == 403
        slot = request(host, "/api/me/agents/attach", {"slot": 1}, old)[1]["token"]
        assert request(host, "/api/me/agents/heartbeat", {}, slot)[0] == 200
        replacement = activate("prover", login())[1]["token"]
        assert request(host, "/api/me/agents/heartbeat", {}, slot)[0] == 401
        assert request(host, "/api/health", token=old)[0] == 401
        web = "pm_web_" + "x"*43
        with svc.db.transaction() as conn:
            conn.execute("INSERT INTO github_sessions VALUES (?,?,?,?)",(digest(web),101,"demo",9999999999))
        devices = post("account", {}, web)[1]["devices"]
        assert len(devices) == 1 and devices[0]["name"] == "laptop"
        assert post("account", {"revoke_device": devices[0]["id"]}, web)[0] == 200
        assert request(host, "/api/health", token=replacement)[0] == 401
        with svc.db.transaction(write=False) as conn:
            dump = "\n".join(conn.iterdump())
        assert old not in dump and replacement not in dump and "fixture-github-token" not in dump


@pytest.mark.parametrize("grant", ["admin", "trusted_verifier"])
def test_shared_device_claim_and_downgrade(tmp_path, github, grant):
    from proofmesh.verifier_pool import RemoteVerifier

    with mock_service(tmp_path / "db") as svc:
        svc.verifier = RemoteVerifier(svc.db, "mock")
        with team_server(svc) as host:
            def setup():
                result = Connection(host, None).request("/auth/github/device/poll", {"device_code": "fixture-device"})
                return Connection(host, result["setup_token"])
            login = setup()
            login.request("/auth/github/account", dict(member_id="tester", code=svc.create_invite()["code"],
                                                      roles=["prover"]))
            spec = dict(name="local-device", role="trusted_verifier")
            route = "/auth/github/device/activate"
            assert request(host, route, spec, login.token)[0] == 403
            with svc.db.transaction() as conn:
                conn.execute("UPDATE github_members SET roles=? WHERE member_id='tester'", (json.dumps([grant]),))
                conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,
                    preferred_member_id) VALUES('team-job','L1','mock','example',0,'DRAFT','another-member')""")
            token = login.request(route, spec)["token"]
            assert request(host, "/api/admin/overview", token=token)[0] == 403
            worker = dict(worker_id="named-worker", backend="mock")
            assert request(host, "/api/verifiers/heartbeat", dict(**worker, capabilities={"only_own": False}), token)[0] == 200
            status, data = request(host, "/api/verifiers/jobs/claim", dict(**worker, only_own=False), token)
            assert status == 200 and data["job"]["job_id"] == "team-job"
            setup().request(route, dict(spec, role="draft_verifier"))
            assert request(host, "/api/health", token=token)[0] == 401


def test_migration_keeps_member_worker_history(tmp_path, github):
    from proofmesh.verifier_pool import RemoteVerifier

    with mock_service(tmp_path / "db") as svc:
        pool = svc.verifier = RemoteVerifier(svc.db, "mock")
        for owner in ("tester", "peer"):
            pool.record_heartbeat(owner + "-node", member_id=owner, trusted=True, backend="mock")
        with svc.db.transaction() as conn:
            conn.execute("UPDATE verifier_workers SET jobs_completed=154,jobs_failed=2 WHERE member_id='tester'")
            conn.execute("INSERT INTO verifier_worker_owners(worker_id,member_id) VALUES('archived-node','tester')")
        with team_server(svc) as host:
            result = Connection(host, None).request("/auth/github/device/poll", {"device_code": "fixture-device"})
            login = Connection(host, result["setup_token"])
            account = login.request("/auth/github/account", dict(member_id="tester",
                                    code=svc.create_invite()["code"], roles=["verifier"]))
            history = account["verifier_history"]
            assert [w["worker_id"] for w in history] == ["tester-node", "archived-node"]
            assert history[0]["jobs_completed"] == 154 and history[0]["online"]
            assert history[1]["last_heartbeat_at"] is None
            node = history[0]["worker_id"]
            spec = dict(role="draft_verifier", name="new-machine")
            token = login.request("/auth/github/device/activate", spec)["token"]
            Connection(host, token).request("/api/verifiers/heartbeat", dict(worker_id=node, backend="mock"))
            worker = next(w for w in pool.pool_status()["workers"] if w["worker_id"] == node)
            assert (worker["member_id"], worker["jobs_completed"], worker["jobs_failed"]) == ("tester", 154, 2)
            assert not worker["trusted"]
