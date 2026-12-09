"""Policy regression tests for verifier trust, frozen contracts, and public hosting."""

import json
import re
import secrets
import socket
import sqlite3
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from email.message import Message
from types import SimpleNamespace
from urllib.request import urlopen

import pytest

from suite_helpers import mock_service

from proofmesh import local_config, server
from proofmesh.db import SCHEMA, ProofMeshDB
from proofmesh.guard import check_scoped_fragment
from proofmesh.invites import member_identifier
from proofmesh.service import ProofMeshService, authenticated_as
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import RemoteVerifier, verification_requester
from proofmesh.worker import VerifierWorker
from test_v02_ops import team_server
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def svc(tmp_path):
    with closing(ProofMeshDB(tmp_path / "policy.db")) as db:
        yield ProofMeshService(db, Verifier("mock"))


def test_g1_worker_endpoints_enforce_token_origin(tmp_path):
    for static_role in ["trusted_verifier", "verifier", "admin"]:
        with mock_service(tmp_path / f"{static_role}.db") as svc:
            pool = svc.verifier = RemoteVerifier(svc.db, "mock")
            legacy = svc.redeem_invite(svc.create_invite()["code"], "legacy")
            static, draft = secrets.token_urlsafe(), secrets.token_urlsafe()
            tokens = {static: dict(role=static_role, member_id="host"), draft: dict(role="draft_verifier", member_id="member")}
            with svc.db.transaction() as conn:
                conn.execute("UPDATE member_tokens SET role='verifier',roles=?", (json.dumps(["verifier"]),))
                conn.executemany("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,preferred_member_id)
                    VALUES(?,'L1','mock','example',0,?,?)""", [
                        ("strict", "AUTHORITATIVE", None), ("a", "DRAFT", "legacy"), ("b", "DRAFT", "member")])
            result = asdict(VerifyResult.failure("mock", "diagnostic"))
            route = "/api/verifiers/jobs/"
            with team_server(svc, tokens) as base:
                for name, key, own in [("legacy", legacy["token"], "a"), ("member", draft, "b")]:
                    worker = dict(backend="mock", worker_id=name)
                    assert request(base, "/api/verifiers/heartbeat", {**worker, "capabilities": {"only_own": False}}, key)[0] == 200
                    assert request(base, route + "claim", {**worker, "trusted": True}, key)[0] == 400
                    status, data = request(base, route + "claim", {**worker, "only_own": False}, key)
                    assert status == 200 and data["job"]["job_id"] == own
                    lease = dict(worker_id=name, lease_epoch=data["job"]["lease_epoch"])
                    for other in ("strict", "a" if own == "b" else "b"):
                        assert request(base, route + other + "/heartbeat", lease, key)[0] == 403
                        assert request(base, route + other + "/complete", dict(**lease, result=result), key)[0] == 403
                    assert request(base, route + own + "/heartbeat", lease, key)[0] == 200
                    assert request(base, route + own + "/complete", dict(**lease, result=result), key)[0] == 200
                    assert request(base, route + "claim", worker, key)[1] == {"job": None}
                status, data = request(base, route + "claim", dict(worker_id="host", backend="mock"), static)
                job = data["job"]
                assert status == 200 and job["job_id"] == "strict"
                lease = dict(worker_id="host", lease_epoch=job["lease_epoch"])
                assert request(base, route + "strict/complete", dict(**lease, result=result), static)[0] == 200
                for workers in (pool.pool_status()["workers"], svc.get_cluster_live()["leaderboards"]["verifiers"]):
                    assert {w["worker_id"]: w["trusted"] for w in workers} == {"host": True, "legacy": False, "member": False}


def test_g1_dispatch_assigns_tier_before_claim(tmp_path):
    for kind, allow_sorry in [("L1", True), ("L1", False), ("L2", False), ("AXIOMS", False)]:
        with closing(ProofMeshDB(tmp_path / f"{kind}-{allow_sorry}.db")) as db:
            pool = RemoteVerifier(db, "mock", l2_enabled=True)
            pool.record_heartbeat("host", member_id="alice", trusted=True, backend="mock",
                                  capabilities={"kinds": ["L1", "AXIOMS", "L2"]})
            signature = "theorem Example : True"

            def check():
                with verification_requester("alice"):
                    return pool._check(signature + " := by trivial", None if kind == "AXIOMS" else signature,
                                       allow_sorry, "Example", [], kind == "L2", "Example")

            with ThreadPoolExecutor(1) as client:
                future = client.submit(check)
                try:
                    job = pool.claim_job("host", member_id="alice", trusted=True, backend="mock", kinds=[kind], wait_seconds=2)["job"]
                    assert job["trust_tier"] == ("DRAFT" if allow_sorry else "AUTHORITATIVE")
                    assert job["preferred_member_id"] == ("alice" if allow_sorry else None)
                    assert (job["affinity_until"] is None) == (not allow_sorry)
                finally:
                    pool.close()
                assert not future.result().ok


def test_g4_fragment_scope_and_comments():
    for source in [
        "end", "end; section", "section", "namespace Inner", "mutual", "/-", "ProofMeshHelpers",
        "ProofMesh.Node_tmp", "proofMeshRootFrozenContract", "namespace ProofMesh.X\nend ProofMesh.X",
        "instance", "export Foo (bar)", "end ProofMesh",
    ]:
        assert check_scoped_fragment(source), source

    source = "/- /- end -/ end -/\nsection Inner\nopen Nat\nlocal instance : Inhabited Nat := ⟨0⟩\nend Inner"
    assert check_scoped_fragment(source) == []
    assert check_scoped_fragment("section; namespace Aux; end Aux; end") == []

    for opener in ["section", "namespace Inner", "mutual", "section\nnamespace Inner"]:
        for declaration in ["instance : Inhabited Nat := ⟨0⟩", "export Nat (succ)"]:
            fragment = opener + "\n" + declaration + "\nend" * len(opener.splitlines())
            assert check_scoped_fragment(fragment) == ["global instance or export in fragment"], fragment
            assert check_scoped_fragment(fragment, allow_global_open=True) == []
            if declaration.startswith("instance"):
                assert check_scoped_fragment(fragment.replace(declaration, "local " + declaration)) == []


def test_g4_all_submission_paths_validate_fragments(svc):
    name = "Conjectures.Demo.Contract"
    child = [dict(node_id="child", statement="True")]
    for kwargs in [dict(shared_prelude="end"), dict(glue_proof="by trivial", child_specs=child, glue_helpers="end"),
                   dict(child_specs=child, glue_proof="end")]:
        with pytest.raises(ValueError, match="end"):
            svc.create_task(name, "True", **kwargs)
    svc.create_task(name, "True", root_node_id="root")
    svc.claim_node("root", "alice", model_id="gpt-5.4")
    for op in (svc.submit_proof, svc.verify_draft):
        for body, helpers in (("end", ""), ("by trivial", "end")):
            with pytest.raises(ValueError, match="end"):
                op("root", "alice", body, helpers=helpers)
    for body, helpers in (("end", ""), ("by trivial", "end")):
        with pytest.raises(ValueError, match="end"):
            svc.submit_refinement("root", "alice", child, body, helpers=helpers)
        with pytest.raises(ValueError, match="end"):
            svc.save_checkpoint("root", "alice", body, helpers=helpers)
        with pytest.raises(ValueError, match="end"):
            svc.replan_node("root", proof_body=body, proof_helpers=helpers)
        with pytest.raises(ValueError, match="end"):
            svc.replan_node("root", child_specs=child, glue_proof=body, glue_helpers=helpers)
        with pytest.raises(ValueError, match="end"):
            svc.propose_replan("root", body, "split", child_specs=child, glue_helpers=helpers)


def test_g4_lean_kernel_accepts_frozen_root(tmp_path):
    lean_bin = local_config.discover_local_verifier_env()["lean_bin"]
    if not lean_bin:
        pytest.skip("local Lean toolchain unavailable")
    name = "Conjectures.Demo.Frozen"
    cases = [
        ("∀ n : Nat, n = n", "by intro n; rfl"),
        ("∀ (α : Type _) (_ : α = Nat), True", "by intros; trivial"),
        ("∀ {α : Type _} (x : α), x = x", "by intro α x; rfl"),
    ]

    def check_root(case):
        index, (statement, body) = case
        with closing(ProofMeshDB(tmp_path / f"root-{index}.db")) as db:
            svc = ProofMeshService(db, Verifier("lean", lean_bin=lean_bin))
            svc.create_task(name, statement, task_id="t", root_node_id="root", shared_prelude="def n : Nat := 1",
                            child_specs=[dict(node_id="child", statement="True")], glue_proof=body)
            svc.claim_node("child", "member", model_id="gpt-5.4")
            assert svc.submit_proof("child", "member", "by trivial")["ok"]
            merged = svc.get_merged_proof("t")["merged_source"]
            assert merged.index("end ProofMesh.Shared") < merged.index("private abbrev proofMeshRootFrozenContract")
            assert merged.index("private abbrev proofMeshRootFrozenContract") < merged.index("namespace ProofMesh.Node_child")
            assert merged.rstrip().endswith("example : proofMeshRootFrozenContract := @" + name)
            compiled = svc.verifier.verify(merged, f"theorem {name} : {statement}")
            assert compiled.ok and compiled.compiler_checked, compiled.diagnostic

    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(check_root, enumerate(cases)))


def test_g6_identity_reservation_and_revocation(svc):
    for invalid in (1, "", "_a", "a b", "a:b", "a\nb", "a\u200bb", "Ａ", "x" * 33):
        with pytest.raises(ValueError):
            member_identifier(invalid)
    invite = svc.create_invite(max_uses=3)["code"]
    with pytest.raises(FileExistsError):
        svc.redeem_invite(invite, "oPS", reserved_members=["Ops"])
    member = svc.redeem_invite(invite, "  A_b  ")
    for index, agent in enumerate(("A_b", "A_b:ide", "Axb:ide")):
        node = f"r{index}"
        svc.create_task("Conjectures.Demo.Identity", "True", root_node_id=node)
        svc.claim_node(node, agent, model_id="gpt-5.4")
    svc.revoke_member_token(member["token_id"])
    with svc.db.transaction(write=False) as conn:
        assert [tuple(r) for r in conn.execute("SELECT status,claimed_by FROM nodes ORDER BY node_id")] == [
            ("OPEN", None), ("OPEN", None), ("LEASED", "Axb:ide")]
        assert [r[0] for r in conn.execute("SELECT outcome FROM contribution_sessions ORDER BY node_id")] == [
            "REVOKED", "REVOKED", "ACTIVE"]
    with pytest.raises(FileExistsError):
        svc.redeem_invite(invite, "a_B")


def test_g6_credential_rejection_without_db(svc, monkeypatch):
    monkeypatch.setattr(svc.db, "transaction", lambda **kw: pytest.fail("credential check queried SQLite"))
    static = secrets.token_urlsafe(32)
    svc.host_credential_pattern = server.credential_pattern([static])
    for value in (static, "pmi_" + secrets.token_urlsafe(18), "pm_" + secrets.token_urlsafe(32)):
        with pytest.raises(ValueError, match="credential"):
            svc.check_submission_credentials({"note": value})
    svc.check_submission_credentials({"note": "induction"})


def test_g6_public_metadata_and_member_note_limits(svc, monkeypatch):
    svc.create_task("Conjectures.Demo.Notes", "True", task_id="t", tags=["team"])
    svc.create_task("Conjectures.Demo.Other", "True", task_id="u")
    now = time.time()
    monkeypatch.setattr(time, "time", lambda: now)
    with authenticated_as("prover", "alice"):
        for _ in range(10):
            for _ in range(5):
                svc.post_note("t", "internal")
            with pytest.raises(ValueError, match="quota"):
                svc.post_note("u", "another task")
            now += 61
        with pytest.raises(ValueError, match="quota"):
            svc.post_note("t", "one more")
    svc.post_note("t", "planner note")
    public = svc.get_cluster_live(public=True)
    assert public["recent_activity"]["recent_notes"] == [] and public["recent_activity"]["recent_notes_count"] == 51
    assert all(t["tags"] == [] for t in public["tasks_summary"])
    private = svc.get_cluster_live()
    assert private["recent_activity"]["recent_notes"][0]["content"] == "planner note"
    assert any(t["tags"] == ["team"] for t in private["tasks_summary"])


def test_g6_proposal_limits_before_compile(svc):
    svc.create_task("Conjectures.Demo.Proposal", "True", task_id="t", root_node_id="r")
    with pytest.raises(ValueError, match="Lean L1"):
        svc.propose_replan("r", "by exact fictional", "split", [dict(node_id="X", statement="True")])
    assert svc.list_replan_proposals("t")["proposals"] == []
    def propose():
        return svc.propose_replan("r", "by exact child", "reason", child_specs=[dict(node_id="child", statement="True")])
    with authenticated_as("prover", "peer"):
        for _ in range(2):
            with pytest.raises(ValueError, match="Lean L1"):
                propose()
        with pytest.raises(ValueError, match="rate limit"):
            propose()
    insert_proposal = """INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,child_specs,
            glue_proof,rationale,target_version,created_at) VALUES(?,'t','r',?,'[]','by trivial','reason',1,0)"""
    with svc.db.transaction() as conn:
        conn.executemany(insert_proposal, [(str(i), f"m{i}") for i in range(19)])
    with authenticated_as("prover", "m0"), pytest.raises(ValueError, match="pending proposal quota"):
        propose()
    with svc.db.transaction() as conn:
        conn.execute(insert_proposal, ("last", "last"))
    with authenticated_as("prover", "new"), pytest.raises(ValueError, match="pending proposal quota"):
        propose()
    assert svc.list_notes("t")["notes"] == []


def test_g6_real_ip_and_no_auth_startup(tmp_path, monkeypatch, capsys):
    for var in ("PROOFMESH_TOKENS_FILE", "PROOFMESH_TOKENS", "PROOFMESH_TOKEN"):
        monkeypatch.delenv(var, raising=False)
    with pytest.raises(SystemExit):
        server.main(["--db", str(tmp_path / "server.db"), "--host", "0.0.0.0", "--verifier-mode", "remote"])
    assert "refusing to bind non-loopback host without authentication" in capsys.readouterr().err
    headers = Message()
    headers["X-Forwarded-For"] = "192.0.2.1, 198.51.100.1"
    for peer, hops, expected in [("127.0.0.1", 0, "127.0.0.1"), ("::1", 1, "198.51.100.1"),
                                  ("::1", 2, "192.0.2.1"), ("::1", 3, "::1"), ("192.0.2.9", 1, "192.0.2.9")]:
        handler = SimpleNamespace(headers=headers, client_address=(peer, 0), server=SimpleNamespace(trust_proxy_hops=hops))
        assert server.Handler._client_ip(handler) == expected


def test_g6_connection_cap_security_headers_and_request_limits(svc):
    with server.ProofMeshHTTPServer(("127.0.0.1", 0), svc, max_connections=1) as host:
        thread = threading.Thread(target=host.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        base = f"http://127.0.0.1:{host.server_port}"
        try:
            with socket.create_connection(host.server_address, timeout=3) as busy:
                busy.sendall(b"GET /live HTTP/1.0\r\n")
                with socket.create_connection(host.server_address, timeout=3) as overflow:
                    assert b"503" in overflow.recv(512)
                busy.sendall(b"\r\n")
                while busy.recv(8192):
                    pass
            while not host.connections.acquire(blocking=False):
                time.sleep(0.005)
            host.connections.release()
            with urlopen(base + "/api/web/bootstrap", timeout=3) as response:
                assert response.headers["X-Frame-Options"] == "DENY"
                assert response.headers["Referrer-Policy"] == "no-referrer"
                assert response.headers.get_content_type() == "application/json"
            while not host.connections.acquire(blocking=False):
                time.sleep(0.005)
            host.connections.release()
            assert request(base, "/api/invites/redeem", {"code": "a" * 4096, "member_id": "a"})[0] == 413
        finally:
            host.shutdown()
            thread.join()


def test_g6_config_permissions_and_opaque_worker_id(tmp_path):
    assert local_config.DEFAULT_CONFIG_PATHS == [local_config.Path.home() / ".config/proofmesh/verifier.json"]
    worker = VerifierWorker("http://localhost", backend="mock")
    assert re.fullmatch("w-[0-9a-f]{8}", worker.worker_id)
    if sys.platform != "win32":
        path = tmp_path / "config.json"
        path.write_text("{}", encoding="utf-8")
        path.chmod(0o666)
        with pytest.raises(ValueError, match="writable"):
            local_config.load_verifier_config(path)
        path.chmod(0o644)
        tmp_path.chmod(0o777)
        try:
            with pytest.raises(ValueError, match="writable"):
                local_config.load_verifier_config(path)
        finally:
            tmp_path.chmod(0o700)


def test_g6_failure_requires_distinct_members_and_trusted_compiler(svc, checked_failure):
    svc.create_task("Conjectures.Demo.Evidence", "True", root_node_id="r")
    for agent, family, checked, expected in [
        ("alice:editor", "one", False, "OPEN"),
        ("alice:terminal", "two", True, "OPEN"),
        ("bob", "three", False, "NEEDS_REPLAN"),
    ]:
        svc.claim_node("r", agent, model_family=family, model_id="gpt-5.4")
        if checked:
            checked_failure(svc, "r")
        result = svc.report_failure("r", agent, "STATEMENT_FALSE", "counterexample", lean_error_digest="peer claim")
        assert result["status"] == expected


def test_g1_g6_migrate_old_queue_and_failure_records(tmp_path):
    path = tmp_path / "legacy.db"
    legacy = SCHEMA.replace("trusted INTEGER NOT NULL DEFAULT 0, ", "").replace(
        "trust_tier TEXT NOT NULL DEFAULT 'AUTHORITATIVE' CHECK(trust_tier IN ('DRAFT','AUTHORITATIVE')),", ""
    ).replace("member_key TEXT NOT NULL DEFAULT '', model_family", "model_family")
    with closing(sqlite3.connect(path)) as conn:
        conn.executescript(legacy)
        conn.executemany("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,
            allow_sorry,preferred_member_id,affinity_until) VALUES(?,'L1','mock','source',0,?,'peer',10)""",
            [("strict", 0), ("draft", 1)])
        conn.execute("INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at) VALUES('old','mock',0)")
        conn.commit()
    for _ in range(2):
        with closing(ProofMeshDB(path)) as db, db.transaction(write=False) as conn:
            jobs = conn.execute("SELECT trust_tier,preferred_member_id,affinity_until FROM verification_jobs ORDER BY job_id")
            assert list(map(tuple, jobs)) == [("DRAFT", "peer", 10), ("AUTHORITATIVE", None, None)]
            assert conn.execute("SELECT trusted FROM verifier_workers").fetchone()[0] == 0
            assert "member_key" in {r["name"] for r in conn.execute("PRAGMA table_info(negative_cache)")}

    with closing(sqlite3.connect(path)) as conn:
        for status in ("QUEUED", "CLAIMED", "DONE", "FAILED", "EXPIRED"):
            conn.execute("""INSERT INTO verification_jobs(job_id,status,kind,backend,source,created_at)
                VALUES(?,?,'L1','mock','example',0)""", (status, status))
        conn.commit()
    with closing(ProofMeshDB(path)) as db:
        jobs = db.conn.execute("SELECT * FROM verification_jobs WHERE job_id NOT IN ('strict', 'draft')").fetchall()
        assert {job["status"] for job in jobs} == {"QUEUED", "CLAIMED", "DONE", "FAILED", "EXPIRED"}
        for job in jobs:
            assert job["source"] == ("example" if job["status"] in ("QUEUED", "CLAIMED") else "")
            assert job["kind"] == "L1" and job["trust_tier"] == "AUTHORITATIVE"
