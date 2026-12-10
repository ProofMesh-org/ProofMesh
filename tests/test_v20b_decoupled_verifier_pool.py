"""Exercise the same durable verifier leases through HTTP, MCP and the operator CLI."""

import json
import os
import secrets
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
from dataclasses import asdict
from pathlib import PurePosixPath
from urllib.error import HTTPError

import pytest

#: Wall-clock budget for "eventually" assertions (a future completes, a row shows
#: up). These are not latency budgets: on a loaded CI runner two seconds is not
#: enough for a thread to finish a PostgreSQL round-trip, which produced
#: intermittent TimeoutError failures on Windows and Python 3.13. Keep the
#: deliberately tight *latency* assertions (``elapsed < ...``) below untouched.
EVENTUAL_TIMEOUT = 30

from lean_probe import lake_usable
from proofmesh import cli, verifier_inventory, verifier_modules, worker as worker_module
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_inventory import image_inventory, project_inventory
from proofmesh.verifier_modules import MAX_MODULE_COUNT, module_inventory
from proofmesh.verifier_pool import RemoteVerifier, verification_requester, worker_kinds
from proofmesh.worker import VerifierWorker
from suite_helpers import leased_mock_task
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
        with db.verification_changed:
            assert db.verification_changed.wait_for(lambda: service.verifier.pool_status()["online_workers"] == 2, 5)
        jobs = [clients.submit(success, base, keys[m], "create_task", **task(m, 2)) for m in ("alice", "bob")]
        assert [j.result()["owner_planner"] for j in jobs] == ["alice", "bob"]
        gate = threading.Barrier(4)

        def prove(member):
            claimed = success(base, keys[member], "claim_next_node", agent_id=member, model_id="gpt-5.4")
            gate.wait(timeout=5)
            args = dict(node_id=claimed["node_id"], agent_id=member, proof_body="by trivial")
            for tool in ("verify_draft", "submit_proof"):
                assert success(base, keys[member], tool, **args)["ok"]
            return claimed["node_id"]

        assert len(set(clients.map(prove, ("a", "b", "c", "d")))) == 4
        assert [t["status"] for t in service.list_tasks()] == ["MERGED", "MERGED"]
        view = api(base, "", token=keys["v1"])
        assert view["verifier_mode"] == "remote" and view["online_workers"] == 2
        assert view["jobs"]["DONE"] == 14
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
        assert waiting.result(timeout=EVENTUAL_TIMEOUT)["job"]["job_id"] != first["job_id"]


@pytest.mark.skipif(not lake_usable(), reason="Lean 4.36.0 toolchain unavailable")
def test_lean_worker_compiles_and_audits(db, tmp_path):
    assert "version 4.36.0" in subprocess.check_output(["lake", "env", "lean", "--version"], cwd=tmp_path, text=True)
    pool = RemoteVerifier(db, "lean")
    service = ProofMeshService(db, pool)
    with team_server(service) as base, VerifierWorker(base, backend="lean", project_dir=tmp_path, poll_wait=.2,
                                                     unsafe_host_l1=os.name == "nt", selfcheck_interval=0) as worker:
        # This fixture compiles from the Host's pinned Lean installation. Publish the
        # same inventory a normal worker reports so it is eligible for shared work.
        pool.record_heartbeat(worker.worker_id, backend="lean", trusted=True, worker_version="2.11.0",
                              capabilities={"kinds": ["L1", "AXIOMS"],
                                            "toolchain": "leanprover/lean4:v4.36.0", "modules": ["Std"]})
        success(base, None, "create_task", **task("real"))
        node = success(base, None, "claim_next_node", agent_id="peer", model_id="gpt-5.4")["node_id"]
        assert success(base, None, "submit_proof", agent_id="peer", node_id=node, proof_body="by trivial")["ok"]
        merged = service.get_merged_proof("real")
        assert merged["status"] == "MERGED"
        audit = service.verifier.check_axioms(merged["merged_source"], merged["module_name"],
                                               allowed_imports=merged["allowed_imports"])
        assert audit.ok and audit.compiler_checked and audit.backend == "lean"
        with db.transaction(write=False) as conn:
            assert [r[0] for r in conn.execute("SELECT kind FROM verification_jobs ORDER BY created_at")] == ["L1", "L1", "AXIOMS"]


def test_crash_failover_and_stale_writeback(db, monkeypatch):
    keys, tokens = roster(left="verifier", right="verifier")
    service = ProofMeshService(db, RemoteVerifier(db, "mock", job_lease_ttl=1, l1_timeout=6))
    leased_mock_task(db, task("crash"), "peer")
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
        result["duration_ms"] = 99999999  # The host clamps this before recording compile time.
        assert api(base, path + "/complete", dict(lease, result=result), keys["right"])["ok"]
        assert submit.result()["ok"] and service.get_merged_proof("crash")["status"] == "MERGED"
        rejected(409, api, base, path + "/complete", dict(stale, result=dict(result, ok=False)), keys["left"])
        assert api(base, path + "/complete", dict(lease, result=result), keys["right"])["ok"]
        rejected(409, api, base, path + "/complete", dict(lease, result=dict(result, duration_ms=1)),
                 keys["right"])
        rejected(404, api, base, "/jobs/missing/heartbeat", lease, keys["right"])
        with db.transaction(write=False) as conn:
            stats = conn.execute("SELECT jobs_completed,total_compile_ms FROM verifier_workers WHERE worker_id='two'").fetchone()
            assert stats[0] == 1 and stats[1] < result["duration_ms"]
        assert api(base, "", token=keys["right"])["jobs"]["DONE"] == 1


def test_pre_guard_and_outer_deadline(db):
    pool = RemoteVerifier(db, "lean", l2_enabled=True, l1_timeout=1)
    assert not pool.verify(SIG + " := by sorry", SIG).ok
    for result in (pool.preflight("import Unknown.Module\n" + SOURCE, SIG),
                   pool.verify(SOURCE, SIG + "X"), pool.check_axioms(SOURCE, "bad-name")):
        assert not result.ok and not result.compiler_checked
    assert sum(pool.pool_status()["jobs"].values()) == 0
    timed = pool.verify(SOURCE, SIG)
    assert not timed.ok and timed.guard_ok and not timed.compiler_checked and "timed out" in timed.errors[0]
    assert pool.pool_status()["jobs"]["EXPIRED"] == 1


def test_same_task_routes_actual_imports_and_skips_incompatible_affinity(db):
    pool = RemoteVerifier(db, "mock", l1_timeout=5, affinity_grace_seconds=30)
    extension = "ResearchSupport.GRH"
    options = dict(allowed_imports=[extension], target_module="Conjectures.Demo.ModuleRouting")
    pool.record_heartbeat("old", member_id="author", trusted=True, backend="mock", capabilities={"kinds": ["L1"]})
    pool.record_heartbeat("extended", trusted=True, backend="mock", capabilities={"modules": [extension]})

    def draft():
        with verification_requester("author"):
            return pool.verify(f"import {extension}\n{SOURCE}", SIG, allow_sorry=True, **options)

    def complete(job):
        result = VerifyResult(True, True, [], "", "", 0, None, "mock", False)
        pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], asdict(result),
                          member_id=job["worker_member_id"], trusted=True)

    with ThreadPoolExecutor(2) as clients:
        extended = clients.submit(draft)
        base = clients.submit(pool.verify, "import Mathlib.Data.Nat.Basic\n" + SOURCE, SIG, **options)
        base_job = pool.claim_job("old", member_id="author", trusted=True, backend="mock", wait_seconds=2)["job"]
        assert base_job["required_imports"] == []
        assert pool.claim_job("old", member_id="author", trusted=True, backend="mock")["job"] is None
        extension_job = pool.claim_job("extended", trusted=True, backend="mock", wait_seconds=2)["job"]
        assert extension_job["required_imports"] == [extension]
        assert extension_job["affinity_until"] == extension_job["created_at"]
        assert extension_job["target_module"] == base_job["target_module"]
        complete(base_job)
        complete(extension_job)
        assert base.result(timeout=EVENTUAL_TIMEOUT).ok and extended.result(timeout=EVENTUAL_TIMEOUT).ok


def test_draft_extension_skips_personal_worker_with_incompatible_affinity(db):
    pool = RemoteVerifier(db, "mock", l1_timeout=5, affinity_grace_seconds=30)
    extension = "ResearchSupport.GRH"
    options = dict(allow_sorry=True, allowed_imports=[extension], target_module="Conjectures.Demo.ModuleRouting")
    pool.record_heartbeat("personal", member_id="author", trusted=True, backend="mock",
                          capabilities={"kinds": ["L1"], "modules": []})
    pool.record_heartbeat("extended", trusted=True, backend="mock",
                          capabilities={"kinds": ["L1"], "modules": [extension]})

    def draft(source):
        with verification_requester("author"):
            return pool.verify(source, SIG, **options)

    def complete(job):
        result = VerifyResult(True, True, [], "", "", 0, None, "mock", False)
        pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], asdict(result),
                          member_id=job["worker_member_id"], trusted=True)

    with ThreadPoolExecutor(2) as clients:
        mathlib = clients.submit(draft, "import Mathlib.Data.Nat.Basic\n" + SOURCE)
        extended = clients.submit(draft, f"import {extension}\n" + SOURCE)
        with pool._cond:
            assert pool._cond.wait_for(
                lambda: pool.pool_status()["jobs"]["QUEUED"] == 2, timeout=EVENTUAL_TIMEOUT)

        personal_job = pool.claim_job("personal", member_id="author", trusted=True, backend="mock",
                                      wait_seconds=2)["job"]
        assert personal_job["required_imports"] == []
        assert personal_job["preferred_member_id"] == "author"
        assert personal_job["affinity_until"] > personal_job["created_at"]
        assert pool.claim_job("personal", member_id="author", trusted=True, backend="mock")["job"] is None

        extension_job = pool.claim_job("extended", trusted=True, backend="mock", wait_seconds=2)["job"]
        assert extension_job["required_imports"] == [extension]
        assert extension_job["preferred_member_id"] == "author"
        assert extension_job["affinity_until"] == extension_job["created_at"]

        complete(personal_job)
        complete(extension_job)
        assert mathlib.result(timeout=EVENTUAL_TIMEOUT).ok and extended.result(timeout=EVENTUAL_TIMEOUT).ok


def test_extension_with_no_online_eligible_worker_fails_before_queueing(db):
    extension = "Conjectures.Demo.Upstream"
    pool = RemoteVerifier(db, "lean", l2_enabled=True, l1_timeout=20, worker_stale_seconds=10)
    capabilities = {"modules": [extension], "l2_modules": [], "kinds": ["L1", "L2"]}
    pool.record_heartbeat("draft", trusted=False, member_id="author", backend="lean",
                          capabilities=capabilities, worker_version="2.11.0")
    pool.record_heartbeat("stale", trusted=True, backend="lean", capabilities=capabilities, worker_version="2.11.0")
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET last_heartbeat_at=0 WHERE worker_id='stale'")
    pool.record_heartbeat("too-old", trusted=True, backend="lean", capabilities=capabilities, worker_version="2.9.0")
    source = f"import {extension}\n{SOURCE}"
    for result in (pool.verify(source, SIG, allowed_imports=[extension]),
                   pool.preflight(source, SIG, allowed_imports=[extension])):
        assert not result.ok and result.guard_ok and not result.compiler_checked
        assert result.errors == [f"No online verifier supports required imports: {extension}"]
    assert sum(pool.pool_status()["jobs"].values()) == 0


def test_standard_mock_worker_routes_permitted_imports_and_preserves_draft_permissions(db, monkeypatch):
    keys, tokens = roster(alice="draft_verifier", shared="verifier")
    pool = RemoteVerifier(db, "mock", l1_timeout=5, l2_enabled=True, affinity_grace_seconds=30)
    source = "import Std\n" + SOURCE
    monkeypatch.setattr(worker_module, "local_image_id", lambda image: "sha256:" + "a" * 64)
    monkeypatch.setattr(worker_module, "image_inventory", lambda image: {"modules": ["ImageOnly"]})

    def draft(owner):
        with verification_requester(owner):
            return pool.verify(source, SIG, allow_sorry=True, allowed_imports=["Std"])

    with team_server(ProofMeshService(db, pool), tokens) as base, ThreadPoolExecutor(1) as clients:
        own = VerifierWorker(base, worker_id="personal", token=keys["alice"], backend="mock", l2_image="fixture")
        own._heartbeat()
        assert pool.preflight(source, SIG, allowed_imports=["Std"]).errors == ["No online verifier supports required imports: Std"]
        assert draft("bob").errors == ["No online verifier supports required imports: Std"]
        assert "not allowed" in pool.verify(source, SIG).errors[0]
        shared = VerifierWorker(base, worker_id="shared", token=keys["shared"], backend="mock")
        shared._heartbeat()
        for owner, worker in (("alice", own), ("bob", shared)):
            pending = clients.submit(draft, owner)
            with pool._cond:
                assert pool._cond.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 1, timeout=EVENTUAL_TIMEOUT)
            if owner == "alice":
                assert not shared.run_once()
            assert worker.run_once()
            result = pending.result(timeout=EVENTUAL_TIMEOUT)
            assert result.ok and result.backend == "mock" and not result.compiler_checked


@pytest.mark.parametrize("draft", [False, True])
def test_mathlib_dispatch_reads_only_worker_kinds_for_personal_affinity(db, draft):
    pool = RemoteVerifier(db, "mock", l1_timeout=5, affinity_grace_seconds=2)
    for member in ("alice", "bob"):
        pool.record_heartbeat(member, member_id=member, trusted=True, backend="mock",
                              capabilities={"kinds": ["L1"], "modules": ["ResearchSupport.Fixture"]})

    def verify():
        with verification_requester("alice"):
            return pool.verify("import Mathlib\n" + SOURCE, SIG, allow_sorry=draft)

    with ThreadPoolExecutor(1) as clients:
        statements = []
        db.conn.set_trace_callback(statements.append)
        pending = clients.submit(verify)
        with pool._cond:
            assert pool._cond.wait_for(
                lambda: db.conn.execute("SELECT 1 FROM verification_jobs WHERE status='QUEUED'").fetchone(), timeout=EVENTUAL_TIMEOUT)
            db.conn.set_trace_callback(None)
        worker_reads = [sql for sql in statements if "FROM verifier_workers" in sql]
        if draft:
            [query] = worker_reads
            assert "member_id='alice'" in query and "worker.max_concurrency" in query
            assert "$.kinds" in query and "SELECT *" not in query and "$.modules" not in query
        else:
            assert not worker_reads
        job = pool.claim_job("alice", member_id="alice", trusted=True, backend="mock")["job"]
        assert job["affinity_until"] == (job["created_at"] + 2 if draft else None)
        result = VerifyResult(True, True, [], "", "", 0, None, "mock", False)
        pool.complete_job(job["job_id"], "alice", job["lease_epoch"], asdict(result), member_id="alice", trusted=True)
        assert pending.result(timeout=EVENTUAL_TIMEOUT).ok


@pytest.mark.parametrize("imports", [[], ["ResearchSupport.Fixture"]])
def test_shared_worker_can_claim_draft_when_stale_heartbeat_reports_free_slot(db, imports):
    pool = RemoteVerifier(db, "mock", l1_timeout=5, affinity_grace_seconds=30)
    heartbeat = dict(trusted=True, backend="mock", capabilities={"modules": imports})
    pool.record_heartbeat("personal", member_id="alice", **heartbeat)
    pool.record_heartbeat("shared", **heartbeat)
    source = "".join(f"import {name}\n" for name in imports) + SOURCE

    def draft():
        with verification_requester("alice"):
            return pool.verify(source, SIG, allow_sorry=True, allowed_imports=imports)

    with ThreadPoolExecutor(2) as clients:
        occupying = clients.submit(pool.verify, SOURCE, SIG)
        first = pool.claim_job("personal", member_id="alice", trusted=True, backend="mock", wait_seconds=1)["job"]
        pool.record_heartbeat("personal", member_id="alice", active_jobs=0, **heartbeat)
        pending = clients.submit(draft)
        peer = pool.claim_job("shared", trusted=True, backend="mock", wait_seconds=1)["job"]
        assert peer["preferred_member_id"] == "alice" and peer["affinity_until"] == peer["created_at"]
        result = asdict(VerifyResult(True, True, [], "", "", 0, None, "mock", False))
        for job in (first, peer):
            pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], result,
                              member_id=job["worker_member_id"], trusted=True)
        assert occupying.result(timeout=EVENTUAL_TIMEOUT).ok and pending.result(timeout=EVENTUAL_TIMEOUT).ok


@pytest.mark.parametrize("module", ["Mathlib", "Std"])
def test_shared_worker_can_claim_when_personal_heartbeat_is_full_without_leases(db, module):
    pool = RemoteVerifier(db, "mock", l1_timeout=5, affinity_grace_seconds=30)
    heartbeat = dict(trusted=True, backend="mock", capabilities={"modules": ["Std"]})
    pool.record_heartbeat("personal", member_id="alice", active_jobs=1, max_concurrency=1, **heartbeat)
    pool.record_heartbeat("shared", **heartbeat)

    def draft():
        with verification_requester("alice"):
            return pool.verify(f"import {module}\n{SOURCE}", SIG, allow_sorry=True, allowed_imports=[module])

    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(draft)
        job = pool.claim_job("shared", trusted=True, backend="mock", wait_seconds=2)["job"]
        assert job is not None
        assert job["preferred_member_id"] == "alice" and job["affinity_until"] == job["created_at"]
        result = asdict(VerifyResult(True, True, [], "", "", 0, None, "mock", False))
        pool.complete_job(job["job_id"], "shared", job["lease_epoch"], result, trusted=True)
        assert pending.result(timeout=EVENTUAL_TIMEOUT).ok


@pytest.mark.parametrize(("kind", "field"), [("L1", "modules"), ("L2", "l2_modules")])
def test_legacy_non_array_inventories_do_not_block_dispatch_or_live_view(db, kind, field):
    pool = RemoteVerifier(db, "mock", l2_enabled=True, l1_timeout=5, l2_timeout=5)
    extension = "ResearchSupport.Fixture"
    for worker in ("legacy-string", "legacy-object"):
        pool.record_heartbeat(worker, trusted=True, backend="mock", capabilities={"kinds": [kind]})
    with db.transaction() as conn:
        conn.executemany("UPDATE verifier_workers SET capabilities=? WHERE worker_id=?",
                         [(json.dumps({"kinds": [kind], field: inventory}), worker)
                          for worker, inventory in (("legacy-string", extension), ("legacy-object", {"module": extension}))])
    pool.record_heartbeat("ready", trusted=True, backend="mock", capabilities={"kinds": [kind], field: [extension]})
    live = ProofMeshService(db, pool).get_cluster_live()
    count = field.removesuffix("s") + "_count"
    assert {worker["worker_id"]: worker[count] for worker in live["leaderboards"]["verifiers"]} == {
        "legacy-object": 0, "legacy-string": 0, "ready": 1,
    }

    check = pool.verify if kind == "L1" else pool.preflight
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(check, f"import {extension}\n{SOURCE}", SIG, allowed_imports=[extension])
        with pool._cond:
            assert pool._cond.wait_for(lambda: pool.pool_status()["jobs"]["QUEUED"] == 1, timeout=EVENTUAL_TIMEOUT)
        claim = dict(trusted=True, backend="mock", kinds=[kind])
        for worker in ("legacy-string", "legacy-object"):
            assert pool.claim_job(worker, **claim)["job"] is None
        job = pool.claim_job("ready", **claim)["job"]
        result = VerifyResult(True, True, [], "", "", 0, None, "mock" if kind == "L1" else "docker", True)
        pool.complete_job(job["job_id"], "ready", job["lease_epoch"], asdict(result), trusted=True)
        assert pending.result(timeout=EVENTUAL_TIMEOUT).ok


def test_project_module_inventory_and_live_projection(db, tmp_path, monkeypatch):
    library = tmp_path / "custom output"
    toolchain = tmp_path / "toolchain"
    toolchain_library = toolchain / "lib/lean"
    toolchain_library.mkdir(parents=True)
    (toolchain_library / "Std.olean").touch()
    for relative in ("Mathlib/Basic.olean", "ResearchSupport/GRH.olean", "Conjectures/Demo/Ready.olean",
                     "Conjectures/Demo/Source.lean", "bad-name.olean"):
        path = library / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
    (tmp_path / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    (tmp_path / "lake-manifest.json").write_text('{"packages":[{"name":"mathlib","rev":"abc123"}]}', encoding="utf-8")

    def run_lake(command, *, output, cwd, **kwargs):
        assert command == ["lake", "env"]
        assert cwd == tmp_path.resolve()
        output.write(f"LEAN_PATH={library.name}\nLEAN_SYSROOT={toolchain}\n".encode())
        return 0, None

    monkeypatch.setattr(verifier_inventory, "run_compiler", run_lake)
    capabilities = project_inventory(tmp_path)
    assert capabilities == dict(modules=["Conjectures.Demo.Ready", "ResearchSupport.GRH", "Std"],
                                toolchain="leanprover/lean4:v4.36.0", mathlib_rev="abc123")
    pool = RemoteVerifier(db, "mock")
    pool.record_heartbeat("extended", trusted=True, backend="mock", capabilities=capabilities)
    service = ProofMeshService(db, pool)
    worker, = service.get_cluster_live()["leaderboards"]["verifiers"]
    assert worker["module_count"] == len(capabilities["modules"])
    assert "modules" not in worker
    public_worker, = service.get_cluster_live(public=True)["leaderboards"]["verifiers"]
    assert "module_count" not in public_worker


def test_authenticated_worker_lists_summarize_large_inventories(db, record_property):
    keys, tokens = roster(reader="planner")
    pool = RemoteVerifier(db, "mock")
    modules = [f"ResearchSupport.Module{i:04}" for i in range(3200)]
    builds = [f"{module}@{'a' * 64}" for module in modules]
    overlays = [f"ResearchSupport.Overlay{i}@{'b' * 64}" for i in range(12)]
    capabilities = dict(modules=modules, l2_modules=modules, module_builds=builds,
                        l2_module_builds=builds, certificate_modules=modules,
                        certificate_module_builds=builds, kinds=["L1"], classes=["SHORT"],
                        reserve_short_slot=True, overlay_profiles={"L1": "fixture"},
                        cached_overlays=overlays)
    for i in range(6):
        pool.record_heartbeat(f"worker-{i}", member_id="peer", trusted=True,
                              backend="mock", capabilities=capabilities)

    with team_server(ProofMeshService(db, pool), tokens) as base:
        _, verifier_body = http(base, "/api/verifiers", token=keys["reader"])
        _, live_body = http(base, "/api/cluster/live", token=keys["reader"])

    record_property("verifiers_bytes", len(verifier_body))
    record_property("cluster_live_bytes", len(live_body))
    assert len(verifier_body) < 50_000
    assert len(live_body) < 50_000
    workers = json.loads(verifier_body)["workers"]
    assert len(workers) == 6
    for worker in workers:
        caps = worker["capabilities"]
        for field in ("modules", "l2_modules", "module_builds", "l2_module_builds",
                      "certificate_modules", "certificate_module_builds"):
            assert field not in caps
            assert caps[field.removesuffix("s") + "_count"] == 3200
        for field in ("kinds", "classes", "reserve_short_slot", "overlay_profiles"):
            assert caps[field] == capabilities[field]
        assert caps["only_own"] is False
        assert caps["cached_overlay_count"] == len(overlays)
        assert caps["cached_overlays"] == overlays[:8]
    for worker in json.loads(live_body)["leaderboards"]["verifiers"]:
        assert worker["module_count"] == worker["l2_module_count"] == 3200
        assert "modules" not in worker and "l2_modules" not in worker
        assert worker["cached_overlays"] == overlays[:8]
        assert worker["cached_overlay_count"] == len(overlays)

    with db.transaction(write=False) as conn:
        stored = json.loads(conn.execute("SELECT capabilities FROM verifier_workers WHERE worker_id='worker-0'")
                            .fetchone()[0])
    assert stored == capabilities


def test_heartbeat_prunes_only_stale_idle_workers(db):
    pool = RemoteVerifier(db, "mock", worker_stale_seconds=90)
    ages = {f"idle-{i}": 100 + i for i in range(6)}
    ages.update(ancient=90_000, completed=90_000, failed=90_000, busy=90_000,
                leased=90_000, uploading=90_000, online=0, other=200)
    members = {"other": "other", "ancient": "retired"}
    for worker in ages:
        pool.record_heartbeat(worker, member_id=members.get(worker, "peer"),
                              trusted=True, backend="mock")
    now = time.time()
    with db.transaction() as conn:
        conn.executemany("UPDATE verifier_workers SET last_heartbeat_at=? WHERE worker_id=?",
                         [(now - age, worker) for worker, age in ages.items()])
        conn.execute("UPDATE verifier_workers SET jobs_completed=1 WHERE worker_id='completed'")
        conn.execute("UPDATE verifier_workers SET jobs_failed=1 WHERE worker_id='failed'")
        conn.execute("UPDATE verifier_workers SET active_jobs=1 WHERE worker_id='busy'")
        conn.execute("""INSERT INTO verification_jobs(job_id, kind, backend, status, source, worker_id,
                     created_at, lease_expires_at) VALUES('lease','L1','mock','CLAIMED',?,'leased',?,?)""",
                     (SOURCE, now, now + 60))
        conn.execute("""INSERT INTO verifier_inventory_parts VALUES
                     ('uploading','batch',0,2,'mock',1,'{}',?)""", (now + 60,))
    pool.record_heartbeat("trigger", member_id="peer", trusted=True, backend="mock")
    assert {w["worker_id"] for w in pool.pool_status()["workers"]} == {
        "idle-0", "idle-1", "idle-2", "idle-3", "completed", "failed", "busy", "leased",
        "uploading", "online", "other", "trigger",
    }


def test_pruning_preserves_worker_cooldown_until_it_can_claim(db, monkeypatch):
    pool = RemoteVerifier(db, "mock", worker_stale_seconds=90)
    heartbeat = dict(member_id="alice", trusted=True, backend="mock")
    now = time.time()
    monkeypatch.setattr(time, "time", lambda: now)
    cooldown_until = now + 60
    for worker in ("cooling", *(f"idle-{i}" for i in range(4))):
        pool.record_heartbeat(worker, **heartbeat)
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET last_heartbeat_at=?", (now - 100,))
        conn.execute("""UPDATE verifier_workers SET last_heartbeat_at=?,cooldown_until=?
            WHERE worker_id='cooling'""", (now - 200, cooldown_until))
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
            VALUES('ready','L1','mock',?,?)""", (SOURCE, now))

    pool.record_heartbeat("trigger", **heartbeat)
    cooling, = [worker for worker in pool.pool_status()["workers"] if worker["worker_id"] == "cooling"]
    assert cooling["status"] == "STALE"
    assert cooling["cooldown_until"] == cooldown_until
    pool.record_heartbeat("cooling", **heartbeat)
    assert pool.claim_job("cooling", **heartbeat) == {"job": None, "cooldown_until": cooldown_until}
    now = cooldown_until
    assert pool.claim_job("cooling", **heartbeat)["job"]["job_id"] == "ready"


def test_pruning_preserves_lease_loss_count_across_reconnect(db, monkeypatch):
    pool = RemoteVerifier(db, "mock", job_lease_ttl=10, worker_stale_seconds=90)
    heartbeat = dict(member_id="alice", trusted=True, backend="mock")
    now = time.time()
    monkeypatch.setattr(time, "time", lambda: now)
    for worker in ("flaky", *(f"idle-{i}" for i in range(4))):
        pool.record_heartbeat(worker, **heartbeat)
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
            VALUES('first','L1','mock',?,?)""", (SOURCE, now))

    first = pool.claim_job("flaky", **heartbeat)["job"]
    assert first["job_id"] == "first"
    now = first["lease_expires_at"]
    db.reclaim_expired_verification_jobs(now, cooldown_seconds=60)
    with db.transaction(write=False) as conn:
        row = conn.execute("SELECT expired_leases,cooldown_until FROM verifier_workers WHERE worker_id='flaky'").fetchone()
    assert row["expired_leases"] == 1 and row["cooldown_until"] is None

    # Advance past both the stale/retention window and the per-member stale cap, then trigger pruning.
    now += 25 * 3600
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET last_heartbeat_at=? WHERE worker_id LIKE 'idle-%'", (now - 100,))
    pool.record_heartbeat("trigger", **heartbeat)
    flaky, = [worker for worker in pool.pool_status()["workers"] if worker["worker_id"] == "flaky"]
    assert flaky["status"] == "STALE" and flaky["expired_leases"] == 1

    # Reconnecting and losing a second lease must reach the cooldown threshold.
    pool.record_heartbeat("flaky", **heartbeat)
    second = pool.claim_job("flaky", **heartbeat)["job"]
    assert second["job_id"] == "first"
    now = second["lease_expires_at"]
    db.reclaim_expired_verification_jobs(now, cooldown_seconds=60)
    with db.transaction(write=False) as conn:
        row = conn.execute("SELECT expired_leases,cooldown_until FROM verifier_workers WHERE worker_id='flaky'").fetchone()
    assert row["expired_leases"] == 2 and row["cooldown_until"] == now + 60
    assert pool.claim_job("flaky", **heartbeat) == {"job": None, "cooldown_until": row["cooldown_until"]}


@pytest.mark.parametrize(("owner", "legacy"), [("alice", False), ("alice", True), (None, True)])
def test_pruned_worker_id_stays_bound_after_reopen(tmp_path, owner, legacy):
    path = tmp_path / "board.db"
    heartbeat = dict(trusted=True, backend="mock")
    if legacy:
        # Simulate a database where the worker row exists before verifier_worker_owners is populated.
        with closing(ProofMeshDB(path)) as seed:
            with seed.transaction() as conn:
                conn.execute(
                    "INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) VALUES('fixed',?,'mock',0)",
                    (owner,),
                )
                conn.execute("DELETE FROM verifier_worker_owners WHERE worker_id='fixed'")
    with closing(ProofMeshDB(path)) as board:
        pool = RemoteVerifier(board, "mock")
        if not legacy:
            pool.record_heartbeat("fixed", member_id=owner, **heartbeat)
            with board.transaction() as conn:
                conn.execute("UPDATE verifier_workers SET last_heartbeat_at=0 WHERE worker_id='fixed'")
        pool.record_heartbeat("trigger", member_id="bob", **heartbeat)
        service = ProofMeshService(board, pool)
        assert [worker["worker_id"] for worker in service.get_cluster_verifiers()["workers"]] == ["trigger"]
        assert [worker["worker_id"] for worker in service.get_cluster_live()["leaderboards"]["verifiers"]] == ["trigger"]

    with closing(ProofMeshDB(path)) as board:
        pool = RemoteVerifier(board, "mock")
        with pytest.raises(ValueError, match="worker_id registered to another member"):
            pool.record_heartbeat("fixed", member_id="bob", **heartbeat)
        with pytest.raises(ValueError, match="worker_id registered to another member"):
            pool.claim_job("fixed", member_id="bob", **heartbeat)
        with pytest.raises(ValueError, match="worker_id registered to another member"):
            pool.record_heartbeat("fixed", member_id="bob", **heartbeat, capabilities={
                "inventory_batch": {"id": "a" * 32, "index": 0, "total": 2}, "modules": ["Std"],
            })
        assert pool.record_heartbeat("fixed", member_id=owner, **heartbeat)["ok"]
        fixed, = [worker for worker in pool.pool_status()["workers"] if worker["worker_id"] == "fixed"]
        assert fixed["member_id"] == owner and fixed["status"] == "ONLINE"


def test_pruning_preserves_worker_with_queued_module_build(db, tmp_path, monkeypatch):
    from test_verifier_admission import IMAGE, _policy

    policy = tmp_path / "admission.json"
    _policy(policy)
    pool = RemoteVerifier(db, "lean", admission_policy=policy, worker_stale_seconds=90)
    heartbeat = dict(member_id="alice", trusted=True, backend="lean", worker_version="2.12.0")
    now = time.time()
    monkeypatch.setattr(time, "time", lambda: now)
    pool.record_heartbeat("builder", **heartbeat, capabilities={
        "build": True, "modules": ["Std"], "modules_image": IMAGE, "modules_baseline_id": pool.policy().baseline_id,
    })
    for i in range(4):
        pool.record_heartbeat(f"idle-{i}", **heartbeat)
    with db.transaction() as conn:
        conn.execute("""INSERT INTO module_build_jobs(
            build_key,module,backend,status,assigned_worker,baseline_id,image,inventory_field,created_at,updated_at
        ) VALUES('k1','Custom.Mod','lean','QUEUED','builder',?,?,'modules',?,?)""",
                     (pool.policy().baseline_id, IMAGE, now, now))

    now += 25 * 3600
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET last_heartbeat_at=? WHERE worker_id LIKE 'idle-%'", (now - 100,))
    pool.record_heartbeat("trigger", **heartbeat)
    builder, = [worker for worker in pool.pool_status()["workers"] if worker["worker_id"] == "builder"]
    assert builder["status"] == "STALE"
    claimed = pool.claim_module_build("builder", member_id="alice", trusted=True, backend="lean")["build"]
    assert claimed is not None and claimed["build_key"] == "k1"


def test_inventory_batch_rejects_cross_member_worker_id_consistently(db):
    pool = RemoteVerifier(db, "mock")
    heartbeat = dict(trusted=True, backend="mock")
    pool.record_heartbeat("shared-id", member_id="alice", **heartbeat)
    for index in (0, 1):
        with pytest.raises(ValueError, match="worker_id registered to another member"):
            pool.record_heartbeat("shared-id", member_id="bob", **heartbeat, capabilities={
                "inventory_batch": {"id": "b" * 32, "index": index, "total": 2}, "modules": ["Std"],
            })
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT member_id FROM verifier_workers WHERE worker_id='shared-id'").fetchone()[0] == "alice"
        assert conn.execute("SELECT count(*) FROM verifier_inventory_parts WHERE worker_id='shared-id'").fetchone()[0] == 0


def test_module_inventory_requires_a_lean_identifier_in_each_path_component():
    dotted_paths = [PurePosixPath("Foo.Bar.olean"), PurePosixPath("Nested.Dir/Module.olean")]
    assert module_inventory(dotted_paths) == []
    assert module_inventory([*dotted_paths, PurePosixPath("Foo/Bar.olean")]) == ["Foo.Bar"]


@pytest.mark.skipif(os.name == "nt", reason="bwrap inventory uses POSIX shell")
def test_bwrap_worker_routes_explicit_std_import(db, tmp_path, monkeypatch):
    project = tmp_path / "workspace"
    external = tmp_path / "installed dependency"
    toolchain = tmp_path / "toolchain"
    for file in (project / ".lake/build/lib/lean/Root.olean", external / "ResearchSupport/Fixture.olean",
                 external / "Invalid\nPhantom.olean", toolchain / "lib/lean/Std.olean"):
        file.parent.mkdir(parents=True, exist_ok=True)
        file.touch()
    (project / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    stored = tmp_path / "cached artifact"
    stored.touch()
    (external / "Linked.olean").symlink_to(stored)
    (external / "Broken.olean").symlink_to(tmp_path / "missing")
    (external / "Directory.olean").symlink_to(project, target_is_directory=True)
    lean_path = os.pathsep.join(map(str, (external, project / ".lake/build/lib/lean")))
    probe_env = dict(os.environ, LEAN_PATH=lean_path, LEAN_SYSROOT=str(toolchain), LAKE_HOME=str(toolchain))
    monkeypatch.setattr(Verifier, "resolve_l1_sandbox", lambda self: "bwrap")
    monkeypatch.setattr(verifier_inventory, "build_l1_bwrap_command",
                        lambda source, *, lake_args, **kwargs: ["lake", "env", *lake_args])

    def run_scan(command, *, output, **kwargs):
        assert command[:4] == ["lake", "env", "sh", "-c"]
        output.write(b"./LakeDiagnostic.olean\n")
        output.flush()
        result = subprocess.run(command[2:], env=probe_env, stdout=output, check=True, timeout=10)
        return result.returncode, None

    monkeypatch.setattr(verifier_inventory, "run_compiler", run_scan)
    pool = RemoteVerifier(db, "lean", l1_timeout=5)
    source = "import Std\n" + SOURCE

    def execute(job):
        assert job["source"] == source and job["required_imports"] == ["Std"]
        return VerifyResult(True, True, [], "", "", 0, None, "lean", True)

    with team_server(ProofMeshService(db, pool)) as base, ThreadPoolExecutor(1) as clients:
        worker = VerifierWorker(base, backend="lean", project_dir=project, l1_sandbox="bwrap", selfcheck_interval=0)
        worker._heartbeat()
        capabilities = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
        assert capabilities["modules"] == ["Linked", "ResearchSupport.Fixture", "Root", "Std"]
        monkeypatch.setattr(worker, "_execute", execute)
        pending = clients.submit(pool.verify, source, SIG, allowed_imports=["Std"])
        assert worker.run_once(wait_seconds=1)
        assert pending.result(timeout=EVENTUAL_TIMEOUT).ok


def test_worker_heartbeat_reads_active_jobs_after_preparing_inventory(db, monkeypatch):
    monkeypatch.setattr(Verifier, "resolve_l1_sandbox", lambda self: "docker")
    monkeypatch.setattr(worker_module, "local_image_id", lambda image: "sha256:" + "a" * 64)
    monkeypatch.setattr(worker_module, "image_inventory", lambda image: {"modules": ["Std"]})
    pages = worker_module.inventory_pages

    def prepare_while_job_starts(inventories, bytes_left):
        yield from pages(inventories, bytes_left)
        with worker._lock:
            worker._active += 1

    monkeypatch.setattr(worker_module, "inventory_pages", prepare_while_job_starts)
    pool = RemoteVerifier(db, "lean")
    with team_server(ProofMeshService(db, pool)) as base:
        worker = VerifierWorker(base, backend="lean", l1_sandbox="docker", l1_image="inventory-fixture")
        worker._heartbeat()
    assert pool.pool_status()["workers"][0]["active_jobs"] == 1


@pytest.mark.parametrize("name_length", [12, 512])
def test_worker_delivers_both_complete_inventories_in_bounded_heartbeats(db, monkeypatch, name_length):
    body_limit = 8 * 1024 * 1024
    large = name_length == 512
    count = 10_000 if large else MAX_MODULE_COUNT + 2
    modules = [f"{'M' * (name_length - 5)}{index:05d}" for index in range(count)]
    modules.append("Z" * 513)
    inventory = {"modules": modules, "toolchain": "😀" * 256, "mathlib_rev": "abc"}
    if large:
        inventory_bytes = len(json.dumps(modules).encode())
        assert inventory_bytes + 4096 < body_limit < 2 * inventory_bytes
    monkeypatch.setattr(worker_module, "local_image_id", lambda image: "sha256:" + "a" * 64)
    monkeypatch.setattr(worker_module, "image_inventory", lambda image: inventory)
    monkeypatch.setattr(Verifier, "resolve_l1_sandbox", lambda self: "docker")

    pool = RemoteVerifier(db, "lean", l1_timeout=8, l2_enabled=True, l2_timeout=8)
    pool.record_heartbeat("large-inventory", trusted=True, backend="lean", worker_version="2.11.0",
                          capabilities={"modules": ["Previous"]})
    sent = []
    with team_server(ProofMeshService(db, pool)) as base:
        worker = VerifierWorker(base, backend="lean", worker_id="large-inventory", l1_sandbox="docker",
                                l1_image="inventory-fixture", l2_image="inventory-fixture", selfcheck_interval=0)
        open_request = worker._opener.open

        def check_body(request, **kwargs):
            assert len(request.data) <= body_limit
            assert kwargs["timeout"] == worker_module.INVENTORY_HEARTBEAT_TIMEOUT
            sent.append(json.loads(request.data)["capabilities"]["inventory_batch"]["index"])
            assert pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]["modules"] == ["Previous"]
            return open_request(request, **kwargs)

        monkeypatch.setattr(worker._opener, "open", check_body)
        worker._heartbeat()

        assert sent == list(range(len(sent))) and len(sent) > 1
        status = pool.pool_status(include_inventory=True)
        assert status["online_workers"] == 1
        capabilities = status["workers"][0]["capabilities"]
        assert capabilities["kinds"] == ["L1", "AXIOMS", "L2"]
        assert capabilities["toolchain"] == inventory["toolchain"]
        for field in ("modules", "l2_modules"):
            assert capabilities[field] == modules
        with ThreadPoolExecutor(1) as clients:
            module = modules[-1]
            for kind, check in (("L1", pool.verify), ("L2", pool.preflight)):
                pending = clients.submit(check, f"import {module}\n{SOURCE}", SIG, allowed_imports=[module])
                job = pool.claim_job("large-inventory", trusted=True, backend="lean", kinds=[kind], wait_seconds=2)["job"]
                assert job and job["required_imports"] == [module]
                result = VerifyResult(True, True, [], "", "", 0, None, "docker" if kind == "L2" else "lean", True)
                pool.complete_job(job["job_id"], job["worker_id"], job["lease_epoch"], asdict(result), trusted=True)
                assert pending.result(timeout=EVENTUAL_TIMEOUT).ok


def test_interrupted_inventory_is_replaced_only_by_a_complete_batch(db):
    pool = RemoteVerifier(db, "lean")
    heartbeat = dict(trusted=True, member_id="alice", backend="lean", worker_version="2.11.0")
    pool.record_heartbeat("node", capabilities={"modules": ["Old"]}, **heartbeat)

    def send(batch, index, module, **overrides):
        return pool.record_heartbeat("node", **{**heartbeat, **overrides}, capabilities={
            "modules": [module], "l2_modules": ["L2." + module],
            "inventory_batch": {"id": batch * 32, "index": index, "total": 2},
        })

    send("a", 0, "Abandoned")
    with pytest.raises(ValueError, match="worker_id registered to another member"):
        send("a", 1, "Foreign", member_id="bob")
    send("b", 0, "First")
    with pytest.raises(ValueError, match="superseded"):
        send("a", 1, "Late")
    assert pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]["modules"] == ["Old"]
    send("b", 1, "Last")
    caps = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
    assert caps["modules"] == ["First", "Last"] and caps["l2_modules"] == ["L2.First", "L2.Last"]
    send("c", 0, "Discarded")
    pool.record_heartbeat("node", capabilities={"modules": ["Single"]}, **heartbeat)
    with pytest.raises(ValueError, match="superseded"):
        send("c", 1, "Late")
    assert pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]["modules"] == ["Single"]


def test_docker_inventory_survives_scan_timeout_only_for_the_same_image(db, monkeypatch):
    first, second = ["sha256:" + char * 64 for char in "ab"]
    image_ids = {"l1:current": first, "l2:current": second}
    available = {first: ["Std"], second: ["ImageOnly"]}
    monkeypatch.setattr(Verifier, "resolve_l1_sandbox", lambda self: "docker")

    def inspect(image):
        if image not in image_ids:
            raise OSError("no local image")
        return image_ids[image]

    def scan(image_id):
        if available[image_id] is None:
            raise subprocess.TimeoutExpired("docker run", 10)
        return {"modules": available[image_id], "toolchain": "lean-fixture"}

    monkeypatch.setattr(worker_module, "local_image_id", inspect)
    monkeypatch.setattr(worker_module, "image_inventory", scan)
    pool = RemoteVerifier(db, "lean", l1_timeout=5, l2_enabled=True)
    with team_server(ProofMeshService(db, pool)) as base, ThreadPoolExecutor(1) as clients:
        def start():
            return VerifierWorker(base, worker_id="docker", backend="lean", l1_sandbox="docker",
                                  l1_image="l1:current", l2_image="l2:current", selfcheck_interval=0)

        start()._heartbeat()
        worker = start()  # No inventory from the previous process is in Worker memory.
        available[first] = None
        # L2 completes in multiple pages while the L1 scan times out.
        available[second] = [f"L2.M{i}" for i in range(MAX_MODULE_COUNT + 1)]
        worker._heartbeat()
        caps = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
        assert caps["modules"] == ["Std"] and caps["toolchain"] == "lean-fixture"
        assert len(caps["l2_modules"]) == MAX_MODULE_COUNT + 1
        source = "import Std\n" + SOURCE
        pending = clients.submit(pool.verify, source, SIG, allowed_imports=["Std"])
        job = pool.claim_job("docker", trusted=True, backend="lean", wait_seconds=2)["job"]
        assert job and job["required_imports"] == ["Std"]
        pool.complete_job(job["job_id"], "docker", job["lease_epoch"],
                          asdict(VerifyResult(True, True, [], "", "", 0, None, "lean", True)), trusted=True)
        assert pending.result(timeout=EVENTUAL_TIMEOUT).ok
        image_ids["l1:current"] = second
        available[second] = None
        worker._heartbeat()
        caps = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
        assert "modules" not in caps and "toolchain" not in caps
        assert len(caps["l2_modules"]) == MAX_MODULE_COUNT + 1
        assert pool.verify(source, SIG, allowed_imports=["Std"]).errors == ["No online verifier supports required imports: Std"]
        available[second] = []
        worker._heartbeat()
        caps = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
        assert caps["modules"] == caps["l2_modules"] == []
        del image_ids["l1:current"]
        worker._heartbeat()
        caps = pool.pool_status(include_inventory=True)["workers"][0]["capabilities"]
        assert "l1_image_id" not in caps and "modules" not in caps


@pytest.mark.skipif(os.name == "nt" or not lake_usable(), reason="Lake and POSIX shell required")
@pytest.mark.parametrize("config_format", ["toml", "lean"])
def test_dependency_only_module_is_discovered_locally_and_in_image_scan(tmp_path, monkeypatch, config_format):
    package = tmp_path / ".lake/packages/support"
    sources = package / "ResearchSupport"
    sources.mkdir(parents=True)
    (tmp_path / "lakefile.toml").write_text(
        'name = "workspace"\n[[require]]\nname = "support"\npath = ".lake/packages/support"\n',
        encoding="utf-8",
    )
    if config_format == "toml":
        config = ('name = "support"\nbuildDir = "compiled"\nleanLibDir = "library"\n'
                  '[[lean_lib]]\nname = "ResearchSupport"\n')
    else:
        config = ('import Lake\nopen Lake DSL\npackage support where\n'
                  '  buildDir := "compiled"\n  leanLibDir := "library"\nlean_lib ResearchSupport\n')
    (package / f"lakefile.{config_format}").write_text(config, encoding="utf-8")
    (sources / "Fixture.lean").write_text("def fixture : True := True.intro\n", encoding="utf-8")
    (tmp_path / "Verify.lean").write_text("import ResearchSupport.Fixture\nimport Std\n#check fixture\n",
                                         encoding="utf-8")
    orphan = tmp_path / ".lake/packages/unused/.lake/build/lib/lean"
    orphan.mkdir(parents=True)
    (orphan / "Unrelated.olean").touch()
    for args in (("update",), ("build", "+ResearchSupport.Fixture")):
        subprocess.run(["lake", *args], cwd=tmp_path, check=True, capture_output=True, timeout=30)
    library = package / "compiled/library"
    namespace = library / "ResearchSupport"
    linked = tmp_path / "cached namespace"
    namespace.rename(linked)
    namespace.symlink_to(os.path.relpath(linked, library), target_is_directory=True)
    (linked / "Loop").symlink_to(library, target_is_directory=True)
    (library / "Alias").symlink_to(linked, target_is_directory=True)
    artifact = linked / "Fixture.olean"
    cached = tmp_path / "cached artifact"
    artifact.rename(cached)
    artifact.symlink_to(os.path.relpath(cached, artifact.parent))
    subprocess.run(["lake", "env", "lean", "Verify.lean"], cwd=tmp_path, check=True, capture_output=True, timeout=30)

    project_modules = project_inventory(tmp_path)["modules"]
    assert {"Alias.Fixture", "ResearchSupport.Fixture", "Std"} <= set(project_modules)
    assert not any(".Loop." in name for name in project_modules)
    assert "Unrelated" not in project_modules

    popen = subprocess.Popen

    def run_image_command(command, **kwargs):
        assert command[:2] == ["docker", "run"] and "--read-only" in command
        assert command[command.index("--network") + 1] == "none"
        return popen(["sh", *command[-2:]], cwd=tmp_path, **kwargs)

    monkeypatch.setattr(subprocess, "Popen", run_image_command)
    assert image_inventory("fixture-verifier")["modules"] == project_modules


def test_image_inventory_force_removes_each_timed_out_container(monkeypatch):
    containers = []
    removals = []

    def run_scan(command):
        containers.append(command[command.index("--name") + 1])
        raise subprocess.TimeoutExpired(command, verifier_inventory.SCAN_TIMEOUT)

    def remove_container(command, *, timeout, **kwargs):
        removals.append(command)
        if len(removals) == 2:
            raise subprocess.TimeoutExpired(command, timeout)
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(verifier_inventory, "_scan_image", run_scan)
    monkeypatch.setattr(subprocess, "run", remove_container)
    for _ in range(2):
        with pytest.raises(subprocess.TimeoutExpired) as failed:
            image_inventory("fixture-verifier")
        assert failed.value.cmd[:2] == ["docker", "run"]

    assert len(set(containers)) == 2
    assert removals == [["docker", "rm", "--force", name] for name in containers]


def test_image_inventory_kills_scan_and_removes_container_when_output_exceeds_limit(monkeypatch):
    popen = subprocess.Popen
    running = []
    removals = []
    limit = 1024
    monkeypatch.setattr(verifier_inventory, "MAX_SCAN_OUTPUT_BYTES", limit)

    def start(command, **kwargs):
        scan = f"import sys, time; sys.stdout.buffer.write(b'x' * {limit + 1}); sys.stdout.flush(); time.sleep(60)"
        process = popen([sys.executable, "-c", scan], **kwargs)
        running.append((command[command.index("--name") + 1], process))
        return process

    def remove(command, **kwargs):
        removals.append(command)
        return subprocess.CompletedProcess(command, 0)

    monkeypatch.setattr(subprocess, "Popen", start)
    monkeypatch.setattr(subprocess, "run", remove)
    with pytest.raises(verifier_inventory.ScanOutputTooLarge, match="output limit"):
        image_inventory("oversized-fixture")
    [(name, process)] = running
    assert process.returncode is not None
    assert removals == [["docker", "rm", "--force", name]]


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
    with closing(ProofMeshDB(path)) as old, old.transaction() as conn:
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES(?,?,?,?,?)",
                     ("old", task("old")["module_name"], "True", "[]", "mock"))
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
            source = ["--db", str(path)]
            assert cli.main(["verifiers", *source, "--json"]) == 0
            assert json.loads(capsys.readouterr().out) == pool.pool_status()
            assert cli.main(["verifiers", *source]) == 0
            listing = capsys.readouterr().out
            assert "remote" in listing and "STALE" in listing and "DONE=1" in listing


def test_l2_routing_and_renewal_during_preflight(db, monkeypatch):
    monkeypatch.setattr(worker_module, "local_image_id", lambda image: "sha256:" + "a" * 64)
    monkeypatch.setattr(worker_module, "image_inventory", lambda image: {"modules": []})
    service = ProofMeshService(db, RemoteVerifier(db, "mock", l2_enabled=True, job_lease_ttl=2, l2_timeout=10))
    node = leased_mock_task(db, task("preflight"), "peer")["node_id"]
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
        def compile_l2(source, l2, allow_sorry, audit_target, *, deadline):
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


@pytest.mark.parametrize("kind", ["L1", "AXIOMS"])
def test_mock_heartbeat_cannot_satisfy_lean_claim_version_check(db, kind):
    pool = RemoteVerifier(db, "lean")
    pool.record_heartbeat("switching", trusted=True, backend="mock", worker_version="2.11.0")
    claim = dict(trusted=True, backend="lean", kinds=[kind])
    with pytest.raises(ValueError, match="v2.10.0"):
        pool.claim_job("switching", **claim)
    pool.record_heartbeat("switching", trusted=True, backend="lean", worker_version="2.9.0")
    with pytest.raises(ValueError, match="v2.10.0"):
        pool.claim_job("switching", **claim)
    pool.record_heartbeat("switching", trusted=True, backend="lean", worker_version="2.10.0")
    assert pool.claim_job("switching", **claim)["job"] is None


def test_protocol_worker_kinds_override_legacy_semver():
    assert worker_kinds("lean", "0.1.0", ["L1", "AXIOMS"], 1) == ["L1", "AXIOMS"]
    assert worker_kinds("lean", "0.1.0", ["L2"], 1) == ["L2"]
    assert worker_kinds("lean", "2.9.0", ["L1", "L2"]) == ["L2"]


def test_protocol_worker_does_not_offer_engine_version_update(db):
    pool = RemoteVerifier(db, "lean")
    response = pool.record_heartbeat(
        "protocol-worker", trusted=True, backend="lean", worker_version="0.1.0",
        capabilities={"protocol_version": 1, "kinds": ["L1"]})
    assert response["update_available"] is False


def test_invalid_protocol_version_is_rejected(db):
    pool = RemoteVerifier(db, "lean")
    with pytest.raises(ValueError, match="protocol_version"):
        pool.record_heartbeat("bad-protocol", trusted=True, backend="lean", worker_version="0.1.0",
                              capabilities={"protocol_version": "1"})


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


def test_invalid_verifier_mode_from_env_fails_before_db(tmp_path, monkeypatch, capsys):
    from proofmesh import server

    monkeypatch.setenv("PROOFMESH_VERIFIER_MODE", "remtoe")
    path = tmp_path / "host.db"
    with pytest.raises(SystemExit) as exc:
        server.main(["--db", str(path)])
    assert exc.value.code == 2
    assert "invalid verifier mode 'remtoe'" in capsys.readouterr().err
    assert not path.exists()


@pytest.mark.parametrize("source,expected", [("discovery", (180, 930)), ("env", (41, 83)),
                                             ("cli", (42, 84)), ("timeout", (43, 83))])
def test_remote_verifier_explicit_timeout_config(source, expected, tmp_path, monkeypatch):
    from proofmesh import local_config, server

    config = tmp_path / "verifier.json"
    config.write_text(json.dumps({"l1_timeout": 41, "l2_timeout": 83}))
    monkeypatch.setattr(local_config, "DEFAULT_CONFIG_PATHS", [config])
    monkeypatch.delenv("PROOFMESH_VERIFIER_CONFIG", raising=False)
    monkeypatch.setenv("PROOFMESH_VERIFIER_MODE", "remtoe")
    args = ["--db", str(tmp_path / "host.db"), "--port", "0", "--verifier-mode", "remote"]
    if source != "discovery":
        monkeypatch.setenv("PROOFMESH_VERIFIER_CONFIG", str(config))
    if source == "cli":
        other = tmp_path / "explicit.json"
        other.write_text(json.dumps({"l1_timeout": 42, "l2_timeout": 84}))
        args.extend(["--config", str(other)])
    if source == "timeout":
        args.extend(["--no-auto-discover", "--l1-timeout", "43"])

    def check_timeouts(host):
        pool = host.service.verifier
        assert pool.mode == "remote"
        assert (pool.l1_timeout, pool.l2_timeout) == expected

    monkeypatch.setattr(server.ProofMeshHTTPServer, "serve_forever", check_timeouts)
    server.main(args)


def test_cooldown_claim_honors_wait_seconds_and_stop_waiting(db):
    pool = RemoteVerifier(db, "mock", worker_stale_seconds=90)
    heartbeat = dict(member_id="alice", trusted=True, backend="mock")
    pool.record_heartbeat("cooling", **heartbeat)
    long_cooldown = time.time() + 60
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET cooldown_until=? WHERE worker_id='cooling'", (long_cooldown,))
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
            VALUES('ready','L1','mock',?,?)""", (SOURCE, time.time()))

    # Long poll must wait out wait_seconds even if unrelated pool notifications arrive.
    stop_nudging = threading.Event()

    def nudge():
        while not stop_nudging.is_set():
            with pool._cond:
                pool._cond.notify_all()
            time.sleep(0.02)

    nudger = threading.Thread(target=nudge)
    nudger.start()
    try:
        started = time.monotonic()
        reply = pool.claim_job("cooling", wait_seconds=0.25, **heartbeat)
        elapsed = time.monotonic() - started
    finally:
        stop_nudging.set()
        nudger.join()
    assert reply == {"job": None, "cooldown_until": long_cooldown}
    assert elapsed >= 0.2

    # Draining/sealing wakes a cooling long-poll promptly instead of blocking shutdown.
    sealed = threading.Event()

    def seal_soon():
        time.sleep(0.1)
        sealed.set()
        with pool._cond:
            pool._cond.notify_all()

    sealer = threading.Thread(target=seal_soon)
    sealer.start()
    started = time.monotonic()
    reply = pool.claim_job("cooling", wait_seconds=5, stop_waiting=sealed.is_set, **heartbeat)
    elapsed = time.monotonic() - started
    sealer.join()
    assert reply == {"job": None, "cooldown_until": long_cooldown}
    assert elapsed < 1.0

    # When cooldown expires within wait_seconds, the worker wakes and claims the queued job.
    short_cooldown = time.time() + 0.15
    with db.transaction() as conn:
        conn.execute("UPDATE verifier_workers SET cooldown_until=? WHERE worker_id='cooling'", (short_cooldown,))
    claimed = pool.claim_job("cooling", wait_seconds=2, **heartbeat)
    assert claimed["job"] is not None and claimed["job"]["job_id"] == "ready"


def test_worker_loop_sleeps_on_cooldown_and_fast_empty_poll(monkeypatch):
    for response in ({"job": None, "cooldown_until": time.time() + 60}, {"job": None}):
        worker = VerifierWorker("http://127.0.0.1:1", worker_id="cooling-box", backend="mock",
                                poll_wait=15, heartbeat_interval=60)
        calls = []

        def fake_post(path, payload, timeout=10):
            calls.append(path)
            if path == "heartbeat":
                return {"ok": True}
            return response

        monkeypatch.setattr(worker, "_post", fake_post)
        worker.start()
        time.sleep(0.35)
        stop_started = time.monotonic()
        worker.stop()
        assert time.monotonic() - stop_started < 0.5
        claim_calls = [p for p in calls if p == "jobs/claim"]
        assert 1 <= len(claim_calls) <= 2
