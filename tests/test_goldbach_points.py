"""The acceptance snapshot and heartbeat outbox survive retries without extra credit."""

from types import SimpleNamespace

import pytest

from proofmesh import goldbach_gateway as gw
from proofmesh import goldbach_points as points
from proofmesh.goldbach_policy import read_setting, save_setting


def setup_task(db):
    with db.transaction() as conn:
        conn.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
            VALUES('L-demo','Demo','True','[]','lean')""")
        conn.execute("""INSERT INTO github_members(github_id,login,member_id,roles,joined_at)
            VALUES(12,'Alice','member','["prover"]',1)""")
        conn.execute("""INSERT INTO nodes(node_id,task_id,statement,imports,status,difficulty,contributor)
            VALUES('one','L-demo','True','[]','VERIFIED','normal','member:1')""")
        save_setting(
            conn,
            gw.GATEWAY_CATALOGUE_SETTING,
            0,
            {"catalogue": {"L-demo": {"problem": "goldbach", "inactive": False}}},
        )


def test_snapshot_does_not_drift_and_reply_loss_does_not_double_credit(pg_db, monkeypatch):
    setup_task(pg_db)
    status = {"run_id": 7, "submission_id": "sub", "verdict": "ACCEPTED", "finished_at": 990}
    gateway = gw.Gateway.__new__(gw.Gateway)
    gateway.backend = gw.PgGatewayStateBackend(pg_db)
    gateway.jobs = {"L-demo": {"state": "checking"}}
    gateway.catalogue = gateway.backend.read_catalogue()
    gateway.clean_checkout = lambda path: None
    gateway.checkout_path = lambda task: None
    monkeypatch.setenv("PROOFMESH_POINTS_ENABLED", "1")
    gateway.record("L-demo", accepted_status=status, state="accepted", submission_id="sub")
    key = points.BATCH + "goldbach:sub"
    with pg_db.transaction() as conn:
        conn.execute("UPDATE nodes SET status='PRUNED'")
        points.freeze(conn, "goldbach", "L-demo", status, 2000)
        assert read_setting(conn, key, {})[0]["nodes"][0]["status"] == "VERIFIED"

    def score(*args, **kwargs):
        assert b"VERIFIED" in kwargs["input"]
        return SimpleNamespace(stdout=b'{"member":6000000}')

    monkeypatch.setattr(points.subprocess, "run", score)
    sent = []

    def send(operation, payload):
        assert operation == "distributions"
        sent.append(payload)
        if len(sent) == 1:
            raise TimeoutError
        return {"state": "posted", "awards": {"12": 101}}

    def run():
        with pg_db.transaction(write=False) as conn:
            batch, version = read_setting(conn, key, {})
        points.distribute(pg_db, SimpleNamespace(post=send), key, batch, version, 2000)

    with pytest.raises(TimeoutError):
        run()
    monkeypatch.setattr(points.time, "time", lambda: 2000)
    points.process_due(pg_db, SimpleNamespace(post=send, retry_at=0), 2000)
    run()
    assert sent[0] == sent[1] == sent[2]
    assert sent[0]["members"] == [[12, "alice", 6000000]]
    with pg_db.transaction(write=False) as conn:
        assert read_setting(conn, points.USER + "12", {})[0]["solve"] == 101


def test_one_fresh_uid_one_renewal(pg_db):
    setup_task(pg_db)
    with pg_db.transaction() as conn:
        conn.execute("""INSERT INTO prover_instances(member_id,slot,agent_id,session_hash,last_seen_at)
                     VALUES('member',1,'member:1','session1',1000),('member',2,'member:2','session2',1000)""")
        conn.execute("""INSERT INTO nodes(node_id,task_id,statement,imports,status,claimed_by,lease_expires_at)
                     VALUES('two','L-demo','True','[]','LEASED','member:2',2000),
                           ('three','L-demo','True','[]','LEASED','member:1',2000)""")
    calls = []

    def send(operation, payload):
        calls.append(payload)
        return {"ok": True, "changes": {"12": {"lease_id": 7, "credited_hours": 1, "next_bonus_at": 4600}}}

    for now in (1000, 1059, 1060):
        points.heartbeat(pg_db, SimpleNamespace(post=send), now)
    assert len(calls) == 2
    assert len(calls[0]["start"]) == 1
    assert calls[1] == {"renew": [7]}
    with pg_db.transaction(write=False) as conn:
        assert read_setting(conn, points.USER + "12", {})[0]["heartbeat"] == 1


def test_pending_and_invalid_receipts_preserve_last_confirmed_award(pg_db):
    setup_task(pg_db)
    key = points.BATCH + "goldbach:sub"
    request = {"gap": "L-demo", "members": [[12, "alice", 6]], "total": 6}
    with pg_db.transaction() as conn:
        save_setting(conn, key, 0, {"request": request, "unbound": {}})

    def apply(reply):
        with pg_db.transaction(write=False) as conn:
            batch, version = read_setting(conn, key, {})
        points.distribute(pg_db, SimpleNamespace(post=lambda *_: reply), key, batch, version, 2000)

    def paid():
        with pg_db.transaction(write=False) as conn:
            assert read_setting(conn, points.USER + "13", None) == (None, 0)
            return read_setting(conn, points.USER + "12", {})[0]["solve"]

    apply({"state": "posted", "awards": {"12": 101}})
    apply({"state": "pending"})
    assert paid() == 101
    for invalid in (None, {}, {"state": "posted"}, {"state": "posted", "awards": {}},
                    {"state": "unknown", "awards": {}}, {"state": "no_credit", "awards": {"12": 2}},
                    {"state": "posted", "awards": {"12": -1}}, {"state": "posted", "awards": {"12": True}},
                    {"state": "posted", "awards": {"12": 1, "13": 2}}):
        with pytest.raises(ValueError):
            apply(invalid)
        assert paid() == 101
    apply({"state": "posted", "awards": {"12": 77}})
    assert paid() == 77
    for _ in range(2):
        apply({"state": "no_credit", "awards": {}})
        assert paid() == 0


def test_disabled_sync_and_accepted_job_rollback(pg_db, monkeypatch):
    setup_task(pg_db)
    gateway = gw.Gateway.__new__(gw.Gateway)
    gateway.backend = gw.PgGatewayStateBackend(pg_db)
    gateway.jobs = {"L-demo": {"state": "checking"}}
    gateway.catalogue = gateway.backend.read_catalogue()
    gateway.clean_checkout = lambda path: None
    gateway.checkout_path = lambda task: None
    status = {"run_id": 7, "submission_id": "sub", "verdict": "ACCEPTED"}
    key = points.BATCH + "goldbach:sub"

    def reject(_jobs):
        raise RuntimeError("synthetic job write failure")

    monkeypatch.setenv("PROOFMESH_POINTS_ENABLED", "1")
    with monkeypatch.context() as patch:
        patch.setattr(gateway.backend, "save_jobs", reject)
        with pytest.raises(RuntimeError, match="synthetic job write failure"):
            gateway.record("L-demo", accepted_status=status, state="accepted", submission_id="sub")
    assert gateway.jobs["L-demo"]["state"] == "checking"
    with pg_db.transaction(write=False) as conn:
        assert read_setting(conn, key, None) == (None, 0)

    monkeypatch.delenv("PROOFMESH_POINTS_ENABLED")
    gateway.record("L-demo", accepted_status=status, state="accepted", submission_id="sub")
    assert gateway.backend.read_jobs()["L-demo"]["state"] == "accepted"
    with pg_db.transaction(write=False) as conn:
        assert read_setting(conn, key, None) == (None, 0)
