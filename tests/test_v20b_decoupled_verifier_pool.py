"""Exercise the same durable verifier leases through HTTP, MCP and the operator CLI."""

import json
import os
import secrets
import shutil
import sqlite3
import subprocess
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
from dataclasses import asdict
from urllib.error import HTTPError

import pytest

from proofmesh import cli
from proofmesh.dashboard import PAGE
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from proofmesh.verifier_pool import RemoteVerifier
from proofmesh.worker import VerifierWorker
from test_mcp_and_merger import http, rpc
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import roster, task


SIG = "theorem proofMeshCheck : True"
SOURCE = SIG + " := by trivial\n"


@pytest.fixture
def db(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.db")) as board:
        yield board


def api(base, path, body=None, token=None):
    return json.loads(http(base, "/api/verifiers" + path, body, token)[1])


def rejected(status, func, *args):
    with pytest.raises(HTTPError) as caught:
        func(*args)
    with caught.value as response:
        assert response.code == status


def test_mock_cluster(db):
    roles = {**dict.fromkeys(("alice", "bob"), "planner"), **dict.fromkeys(("a", "b", "c", "d"), "prover"),
             **dict.fromkeys(("v1", "v2"), "verifier")}
    keys, tokens = roster(**roles)
    service = ProofMeshService(db, RemoteVerifier(db, "mock", l1_timeout=8))
    with team_server(service, tokens) as base, ExitStack() as stack, ThreadPoolExecutor(4) as clients:
        for name in ("v1", "v2"):
            stack.enter_context(VerifierWorker(base, token=keys[name], worker_id=name, backend="mock", poll_wait=.2))
        jobs = [clients.submit(success, base, keys[m], "create_task", **task(m, 2)) for m in ("alice", "bob")]
        assert [j.result()["owner_planner"] for j in jobs] == ["alice", "bob"]
        gate = threading.Barrier(4)

        def prove(member):
            claimed = success(base, keys[member], "claim_next_node", agent_id=member)
            gate.wait(timeout=5)
            args = dict(node_id=claimed["node_id"], agent_id=member, proof_body="by trivial")
            for tool in ("verify_draft", "submit_proof"):
                assert success(base, keys[member], tool, **args)["ok"]
            return claimed["node_id"]

        assert len(set(clients.map(prove, ("a", "b", "c", "d")))) == 4
        assert [t["status"] for t in service.list_tasks()] == ["MERGED", "MERGED"]
        view = api(base, "", token=keys["v1"])
        assert view["verifier_mode"] == "remote" and view["online_workers"] == 2
        assert view["jobs"]["DONE"] == 10
        assert all(w["status"] == "ONLINE" and w["jobs_completed"] > 0 for w in view["workers"])


def test_worker_capacity_is_enforced_by_job_leases(db):
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("limited", trusted=True, backend="mock", max_concurrency=2)
    with db.transaction() as conn:
        conn.executemany("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                            VALUES(?,'L1','mock',?,?)""",
                         ((str(i), SOURCE, time.time()) for i in range(4)))

    # Two simultaneous clients using one worker identity share its capacity.
    with ThreadPoolExecutor(4) as clients:
        claims = list(clients.map(lambda _: pool.claim_job("limited", trusted=True, backend="mock")["job"], range(4)))
    claimed = [job for job in claims if job is not None]
    assert len(claimed) == 2

    # A delayed heartbeat must not free slots still held by job leases.
    pool.record_heartbeat("limited", trusted=True, backend="mock", max_concurrency=2, active_jobs=0)
    assert pool.claim_job("limited", trusted=True, backend="mock")["job"] is None
    first = claimed[0]
    result = asdict(Verifier("mock").verify(SOURCE, SIG))
    pool.complete_job(first["job_id"], "limited", first["lease_epoch"], result, trusted=True)
    assert pool.claim_job("limited", trusted=True, backend="mock")["job"] is not None
    assert pool.claim_job("limited", trusted=True, backend="mock")["job"] is None

    # Expired leases become available to the same worker again.
    assert db.reclaim_expired_verification_jobs(time.time() + pool.job_lease_ttl + 1) == 2
    assert pool.claim_job("limited", trusted=True, backend="mock")["job"] is not None


def test_worker_capacity_long_poll_wakes_on_completion(db):
    pool = RemoteVerifier(db, "mock")
    with db.transaction() as conn:
        conn.executemany("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                            VALUES(?,'L1','mock',?,?)""",
                         ((str(i), SOURCE, time.time()) for i in range(2)))
    first = pool.claim_job("single", trusted=True, backend="mock")["job"]
    with ThreadPoolExecutor(1) as clients:
        waiting = clients.submit(pool.claim_job, "single", trusted=True, backend="mock", wait_seconds=3)
        with pytest.raises(TimeoutError):
            waiting.result(timeout=.1)
        pool.complete_job(first["job_id"], "single", first["lease_epoch"],
                          asdict(Verifier("mock").verify(SOURCE, SIG)), trusted=True)
        assert waiting.result(timeout=2)["job"]["job_id"] != first["job_id"]


@pytest.mark.skipif(not shutil.which("lake"), reason="lake is unavailable")
def test_lean_worker_compiles_and_audits(db, tmp_path):
    assert "version 4.36.0" in subprocess.check_output(["lake", "env", "lean", "--version"], cwd=tmp_path, text=True)
    service = ProofMeshService(db, RemoteVerifier(db, "lean"))
    with team_server(service) as base, VerifierWorker(base, backend="lean", project_dir=tmp_path, poll_wait=.2,
                                                     unsafe_host_l1=os.name == "nt"):
        success(base, None, "create_task", **task("real"))
        node = success(base, None, "claim_next_node", agent_id="peer")["node_id"]
        assert success(base, None, "submit_proof", agent_id="peer", node_id=node, proof_body="by trivial")["ok"]
        merged = service.get_merged_proof("real")
        assert merged["status"] == "MERGED"
        audit = service.verifier.check_axioms(merged["merged_source"], merged["module_name"],
                                               allowed_imports=merged["allowed_imports"])
        assert audit.ok and audit.compiler_checked and audit.backend == "lean"
        with db.transaction(write=False) as conn:
            assert [r[0] for r in conn.execute("SELECT kind FROM verification_jobs ORDER BY created_at")] == ["L1", "AXIOMS"]


def test_crash_failover_and_stale_writeback(db, monkeypatch):
    keys, tokens = roster(left="verifier", right="verifier")
    service = ProofMeshService(db, RemoteVerifier(db, "mock", job_lease_ttl=1, l1_timeout=6))
    service.create_task(**task("crash"))
    service.claim_next_node("peer")
    with team_server(service, tokens) as base, ThreadPoolExecutor(1) as clients:
        submit = clients.submit(service.submit_proof, "crashRoot", "peer", "by trivial")
        claim = dict(worker_id="one", backend="mock", wait_seconds=3)
        old = api(base, "/jobs/claim", claim, keys["left"])["job"]
        path = "/jobs/" + old["job_id"]
        stale = dict(worker_id="one", lease_epoch=old["lease_epoch"])
        rejected(409, api, base, path + "/heartbeat", stale, keys["right"])
        result = asdict(Verifier("mock").verify(old["source"], old["expected_signature"]))
        # The first worker disappears. Start the replacement's long poll near the
        # end of its lease and let the host expire it on its own clock.
        clock = time.time
        remaining = old["lease_expires_at"] - clock()
        monkeypatch.setattr(time, "time", lambda: clock() + max(0, remaining - 0.25))
        current = api(base, "/jobs/claim", dict(claim, worker_id="two"), keys["right"])["job"]
        assert current["job_id"] == old["job_id"] and current["lease_epoch"] == old["lease_epoch"] + 1
        lease = dict(worker_id="two", lease_epoch=current["lease_epoch"])
        assert api(base, path + "/heartbeat", lease, keys["right"])["ok"]
        for field, invalid in (("ok", 1), ("guard_ok", "yes"), ("errors", [False]), ("lean_error_digest", 5),
                               ("verifiable_fact", None), ("duration_ms", True),
                               ("peak_rss_mb", "1"), ("backend", {}), ("compiler_checked", 0), ("diagnostic", [])):
            rejected(400, api, base, path + "/complete", dict(lease, result=dict(result, **{field: invalid})),
                     keys["right"])
        assert api(base, path + "/complete", dict(lease, result=result), keys["right"])["ok"]
        assert submit.result()["ok"] and service.get_merged_proof("crash")["status"] == "MERGED"
        rejected(409, api, base, path + "/complete", dict(stale, result=dict(result, ok=False)), keys["left"])
        rejected(409, api, base, path + "/complete", dict(lease, result=result), keys["right"])
        rejected(404, api, base, "/jobs/missing/heartbeat", lease, keys["right"])
        assert api(base, "", token=keys["right"])["jobs"]["DONE"] == 1


def test_pre_guard_and_outer_deadline(db):
    pool = RemoteVerifier(db, "lean", l2_enabled=True, l1_timeout=1)
    service = ProofMeshService(db, pool)
    service.create_task(**task("guard"))
    service.claim_next_node("peer")
    assert not service.submit_proof("guardRoot", "peer", "by sorry")["ok"]
    for result in (pool.preflight("import Unknown.Module\n" + SOURCE, SIG),
                   pool.verify(SOURCE, SIG + "X"), pool.check_axioms(SOURCE, "bad-name")):
        assert not result.ok and not result.compiler_checked
    assert sum(pool.pool_status()["jobs"].values()) == 0
    timed = pool.verify(SOURCE, SIG)
    assert not timed.ok and timed.guard_ok and not timed.compiler_checked and "timed out" in timed.errors[0]
    assert pool.pool_status()["jobs"]["EXPIRED"] == 1


def test_exhausted_leases_and_close(db):
    pool = RemoteVerifier(db, "mock", l1_timeout=5)
    with ThreadPoolExecutor(2) as clients:
        waiting = clients.submit(pool.verify, SOURCE, SIG)
        for epoch in (1, 2, 3):
            job = pool.claim_job("worker", trusted=True, backend="mock", wait_seconds=1)["job"]
            assert job["lease_epoch"] == job["attempts"] == epoch
            db.reclaim_expired_leases(now=job["lease_expires_at"])
        assert "max attempts" in waiting.result(timeout=1).errors[0]
        check = clients.submit(pool.verify, SOURCE, SIG)
        pool.claim_job("worker", trusted=True, backend="mock", wait_seconds=1)
        poll = clients.submit(pool.claim_job, "worker", trusted=True, backend="mock", wait_seconds=30)
        pool.close()
        assert "closed" in check.result(timeout=1).errors[0]
        assert poll.result(timeout=1) == {"job": None}


def test_rbac(db):
    keys, tokens = roster(p="planner", b="prover", a="admin", v="verifier")
    legacy = "pm_" + secrets.token_urlsafe()
    service = ProofMeshService(db, RemoteVerifier(db, "mock"))
    with team_server(service, tokens, token=legacy) as base:
        for path in ("/", "/api/tasks", "/api/leaderboard", "/api/dispatch/queue", "/mcp"):
            rejected(403, http, base, path, None, keys["v"])
        rejected(403, http, base, "/mcp", rpc("tools/list"), keys["v"])
        assert json.loads(http(base, "/api/health", token=keys["v"])[1])["verifier_mode"] == "remote"
        for key in [*keys.values(), legacy]:
            assert api(base, "", token=key)["verifier_mode"] == "remote"
        for path in ("/heartbeat", "/jobs/claim", "/jobs/x/heartbeat", "/jobs/x/complete"):
            for role in ("p", "b"):
                rejected(403, api, base, path, {}, keys[role])
        for member in ("p", "a"):
            assert success(base, keys[member], "get_cluster_verifiers")["online_workers"] == 0
        assert call(base, keys["b"], "get_cluster_verifiers")["error"]["code"] == -32003
        for token, worker in ((keys["a"], "admin"), (legacy, "legacy")):
            assert api(base, "/heartbeat", dict(worker_id=worker, backend="mock"), token)["ok"]
        for changes in (dict(worker_id="../x"), dict(worker_id="x"*81), dict(backend="docker"),
                        dict(kinds=["unknown"]), dict(wait_seconds=31), dict(member_id="p")):
            rejected(400, api, base, "/jobs/claim", dict({"worker_id": "v", "backend": "mock"}, **changes), keys["v"])


def test_cli_migration_and_dashboard(tmp_path, capsys):
    path = tmp_path / "old.db"
    with closing(sqlite3.connect(path)) as old:
        old.execute("""CREATE TABLE tasks (task_id TEXT PRIMARY KEY, module_name TEXT NOT NULL,
                    frozen_statement TEXT NOT NULL, imports TEXT NOT NULL, backend TEXT NOT NULL,
                    status TEXT NOT NULL DEFAULT 'ACTIVE', merged_source TEXT, merge_error TEXT)""")
        old.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES(?,?,?,?,?)",
                    ("old", task("old")["module_name"], "True", "[]", "mock"))
        old.commit()
    out = tmp_path / "tokens.json"
    assert cli.main(["init-tokens", "--planner", "p1,p2", "--provers", "b1", "--verifiers", "v1,v2",
                     "--admins", "lead", "--out", str(out)]) == 0
    tokens = json.loads(out.read_text())
    assert len(tokens) == 6 and all(k.startswith("pm_") for k in tokens)
    verifier_keys = [k for k, v in tokens.items() if v["role"] == "verifier"]
    assert {tokens[k]["member_id"] for k in verifier_keys} == {"v1", "v2"}
    output = capsys.readouterr().out
    assert all(k not in output for k in tokens)
    with closing(ProofMeshDB(path)) as db:
        local = ProofMeshService(db, Verifier("mock"))
        assert local.list_tasks()[0]["task_id"] == "old" and local.get_cluster_verifiers()["verifier_mode"] == "local"
        pool = RemoteVerifier(db, "mock", worker_stale_seconds=.02, l1_timeout=5)
        with team_server(ProofMeshService(db, pool), tokens) as base, ThreadPoolExecutor(1) as clients:
            result = clients.submit(pool.verify, SOURCE, SIG)
            with pool._cond:
                assert pool._cond.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"], timeout=1)
            assert cli.main(["verifier-worker", "--once", "--url", base, "--token", verifier_keys[0],
                             "--backend", "mock", "--worker-id", "cli"]) == 0
            assert result.result(timeout=1).ok
            time.sleep(.03)
            for source in (["--url", base, "--token", verifier_keys[0]], ["--db", str(path)]):
                assert cli.main(["verifiers", *source, "--json"]) == 0
                assert json.loads(capsys.readouterr().out) == pool.pool_status()
                assert cli.main(["verifiers", *source]) == 0
                listing = capsys.readouterr().out
                assert "remote" in listing and "STALE" in listing and "DONE=1" in listing
    assert "验证节点池 · Verifier Pool" in PAGE and "'/api/verifiers'" in PAGE


def test_l2_routing_and_renewal_during_preflight(db, monkeypatch):
    service = ProofMeshService(db, RemoteVerifier(db, "mock", l2_enabled=True, job_lease_ttl=2, l2_timeout=10))
    service.create_task(**task("preflight"))
    node = service.claim_next_node("peer")["node_id"]
    with team_server(service) as base, ThreadPoolExecutor(1) as clients:
        basic = VerifierWorker(base, backend="mock", worker_id="basic")
        capable = VerifierWorker(base, backend="mock", worker_id="container", l2_image="test-fixture")
        started_at = now = time.time()
        monkeypatch.setattr(time, "time", lambda: now)
        renewed = threading.Event()
        post = capable._post

        def observe_post(path, payload, **options):
            renewing = now > started_at and path.startswith("jobs/") and path.endswith("/heartbeat")
            reply = post(path, payload, **options)
            if renewing:
                renewed.set()
            return reply

        monkeypatch.setattr(capable, "_post", observe_post)
        # Let the actual keeper renew the job, then finish beyond its original TTL.
        def compile_l2(source, l2, allow_sorry, audit_target):
            nonlocal now
            assert l2 and not allow_sorry and audit_target == task("preflight")["module_name"]
            now += 1.5
            assert renewed.wait(5)
            now += 1.0
            return [], True, None

        monkeypatch.setattr(capable.verifier, "_compile", compile_l2)
        submit = clients.submit(service.submit_proof, node, "peer", "by trivial")
        assert basic.run_once(wait_seconds=1)
        with service.verifier._cond:
            assert service.verifier._cond.wait_for(lambda: service.get_cluster_verifiers()["jobs"]["QUEUED"], 1)
        assert not basic.run_once()
        capable._heartbeat()
        assert capable.run_once()
        assert submit.result()["ok"]
        assert service.get_merged_proof("preflight")["status"] == "PREFLIGHT_PASSED"
        with db.transaction(write=False) as conn:
            job = conn.execute("SELECT * FROM verification_jobs WHERE kind='L2'").fetchone()
            assert job["attempts"] == 1 and job["worker_id"] == "container" and job["completed_at"] > job["started_at"] + 2


def test_failed_check_is_counted_once(db):
    pool = RemoteVerifier(db, "mock", l1_timeout=5)
    with ThreadPoolExecutor(1) as clients:
        wait = clients.submit(pool.verify, SOURCE, SIG)
        job = pool.claim_job("w", trusted=True, backend="mock", wait_seconds=1)["job"]
        report = asdict(Verifier("mock").verify(SOURCE, SIG))
        report.update(errors=["failed"], duration_ms=0)
        pool.complete_job(job["job_id"], "w", job["lease_epoch"], report, trusted=True)
        assert not wait.result(timeout=1).ok
    worker, = pool.pool_status()["workers"]
    # A reported 0 ms must not be inflated. The non-zero bound of this cap is asserted
    # deterministically under a frozen clock in test_duration_bounds_and_terminal_pruning.
    assert (worker["jobs_completed"], worker["jobs_failed"], worker["total_compile_ms"]) == (0, 1, 0)


def test_claim_requires_registered_capabilities(db):
    pool = RemoteVerifier(db, "mock", l2_enabled=True)
    with db.transaction() as conn:
        conn.executemany("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                            VALUES(?,?,'mock',?,?)""",
                         [("l1", "L1", SOURCE, time.time()), ("ax", "AXIOMS", SOURCE, time.time()),
                          ("l2", "L2", SOURCE, time.time())])
    # L2 needs a container image, so a worker that never declared it must not receive L2 jobs.
    with pytest.raises(ValueError, match="registered support"):
        pool.claim_job("fresh", trusted=True, backend="mock", kinds=["L2"])
    # A worker without a heartbeat keeps the historical L1/AXIOMS default.
    assert pool.claim_job("fresh", trusted=True, backend="mock", kinds=["L1"])["job"]["job_id"] == "l1"
    pool.record_heartbeat("plain", trusted=True, backend="mock", capabilities={"kinds": ["L1"]})
    with pytest.raises(ValueError, match="registered support"):
        pool.claim_job("plain", trusted=True, backend="mock", kinds=["AXIOMS"])
    assert pool.claim_job("plain", trusted=True, backend="mock")["job"] is None
    pool.record_heartbeat("full", trusted=True, backend="mock", max_concurrency=2,
                          capabilities={"kinds": ["L1", "AXIOMS", "L2"]})
    assert pool.claim_job("full", trusted=True, backend="mock")["job"]["job_id"] == "ax"
    assert pool.claim_job("full", trusted=True, backend="mock", kinds=["L2"])["job"]["job_id"] == "l2"


def test_heartbeat_rejects_unverifiable_worker_version(db):
    pool = RemoteVerifier(db, "lean")
    for version in ("latest", "2.10", "v2.10.0-rc1", "2.10.0.1"):
        with pytest.raises(ValueError, match="worker_version"):
            pool.record_heartbeat("w", trusted=True, backend="lean", worker_version=version)
    # A worker newer than the Host is accepted: nothing trusts a higher worker_version, and rejecting
    # it would strand canary workers during a rolling upgrade.
    assert pool.record_heartbeat("w", trusted=True, backend="lean", worker_version="99.0.0")["ok"]
    # An unreported version stays acceptable and is still barred from Lean L1 by the claim gate.
    assert pool.record_heartbeat("w", trusted=True, backend="lean")["ok"]
    with pytest.raises(ValueError, match="v2.10.0"):
        pool.claim_job("w", trusted=True, backend="lean", kinds=["L1"])
    assert pool.record_heartbeat("w", trusted=True, backend="lean", worker_version="2.10.0")["ok"]
    assert pool.record_heartbeat("m", trusted=True, backend="mock", worker_version="latest")["ok"]


def test_remote_host_defaults_without_lake(tmp_path, monkeypatch):
    from proofmesh import server

    monkeypatch.setenv("PATH", str(tmp_path))
    monkeypatch.setenv("PROOFMESH_VERIFIER_MODE", "remote")
    observed = []

    def inspect_host(host):
        pool = host.service.verifier
        observed.append((pool.mode, pool.backend, pool.l2_image, pool.job_lease_ttl))

    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", inspect_host)
    server.main(["--db", str(tmp_path / "host.db"), "--port", "0", "--remote-l2", "--job-lease-ttl", "7"])
    assert observed == [("remote", "lean", "remote", 7)]
