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
