"""Exercise the real HTTP, MCP, CLI and SQLite boundaries of self-service membership."""

import hashlib
import json
import secrets
import sqlite3
import sys
import threading
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import pytest

from proofmesh import __version__
from suite_helpers import case_context, mock_service

from proofmesh import cli
from proofmesh.db import ProofMeshDB
from proofmesh.invites import digest, static_token_map
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from proofmesh.verifier_pool import RemoteVerifier
from test_mcp_and_merger import http, rpc
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster

INVITES = "/api/admin/invites"
TOKENS = "/api/admin/tokens"
REDEEM = "/api/invites/redeem"
DENIED = {"error": "invalid, expired, or exhausted invite code"}


@pytest.fixture
def service(tmp_path):
    with closing(ProofMeshDB(tmp_path / "team.db")) as db:
        yield ProofMeshService(db, Verifier("mock"))


def request(base, path, data=None, token=None, origin=None):
    try:
        status, body = http(base, path, data, token, origin)
        return status, json.loads(body)
    except HTTPError as exc:
        with exc:
            return exc.code, json.load(exc)


API = "/api/me/agents"


class Connection:
    def __init__(self, base, token):
        self.base = base
        self.token = token

    def request(self, path, data=None):
        status, result = request(self.base, path, data, self.token)
        assert 200 <= status < 300, result
        return result


def redeem(base, code, member):
    return request(base, REDEEM, {"code": code, "member_id": member})


def test_live_issuance_roles_revocation_and_storage(service, tmp_path, monkeypatch):
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    service.verifier = RemoteVerifier(service.db, "mock")
    keys, static = roster(owner="admin", existing="planner")
    admin = keys["owner"]
    with team_server(service, static) as base:
        status, invite = request(base, INVITES, {"roles": ["prover"], "max_uses": 3}, admin)
        assert status == 201 and invite["created_by"] == "owner"
        assert invite["url"] == f"/join#invite?code={invite['code']}&scope={invite['role']}"
        code = invite["code"]
        status, personal = redeem(base, "  " + code, "member")
        assert status == 201
        token, tid = personal["token"], personal["token_id"]
        assert token.isascii() and token.startswith("pm_")
        assert personal["token_hint"] == token[:6] + "…" + token[-4:]
        for member in ("existing", "member", " existing ", "member  "):
            assert redeem(base, code, member) == (409, {"error": "member_id is already registered"})
        assert request(base, INVITES, token=admin)[1][0]["uses_count"] == 1
        status, health = request(base, "/api/health", token=token)
        assert status == 200 and health["roles"] == ["prover"] and health["member_id"] == "member"
        used = service.list_member_tokens()[0]["last_used_at"]
        assert used is not None
        status, tools = request(base, "/mcp", rpc("tools/list"), token)
        assert status == 200 and "claim_node" in [t["name"] for t in tools["result"]["tools"]]
        assert request(base, "/api/verifiers/heartbeat", {"worker_id": "worker", "backend": "mock"}, token)[0] == 403
        assert service.list_member_tokens()[0]["last_used_at"] == used
        assert request(base, "/api/verifiers/heartbeat", {"worker_id": token, "backend": "mock"}, admin)[0] == 400
        _, response = request(base, "/mcp", rpc("tools/call", {"name": "claim_next_node",
                              "arguments": {"agent_id": "member", "model_id": code}}), token)
        assert response["result"]["isError"] and code not in json.dumps(response)
        public = request(base, "/api/cluster/live")[1]
        listing = request(base, TOKENS, token=admin)[1]
        assert {t["source"] for t in listing} == {"static", "dynamic"}
        metadata = json.dumps([public, listing, service.list_invites()], ensure_ascii=False)
        for secret in (code, token):
            hashed = hashlib.sha256(secret.encode()).hexdigest()
            assert hashed not in metadata and secret not in metadata
            dump = "\n".join(service.db.conn.iterdump())
            assert hashed in dump and secret not in dump
            for file in tmp_path.glob("team.db*"):
                assert secret.encode() not in file.read_bytes()

        path = INVITES + "/" + invite["invite_id"] + "/revoke"
        status, revoked = request(base, path, {}, admin)
        assert status == 200 and not revoked["active"]
        assert request(base, path, {}, admin)[1]["revoked_at"] == revoked["revoked_at"]
        assert redeem(base, code, "other") == (403, DENIED)
        assert request(base, "/api/health", token=token)[0] == 200
        assert request(base, TOKENS + "/" + tid + "/revoke", {}, admin)[0] == 200
        for route, data in (("/api/health", None), ("/mcp", rpc("ping"))):
            assert request(base, route, data, token)[0] == 401
        assert request(base, TOKENS + "/missing/revoke", {}, admin)[0] == 404

        invite = service.create_invite(role="planner")
        assert redeem(base, invite["code"], "MEMBER")[0] == 409
        status, result = redeem(base, invite["code"], "planner2")
        assert status == 201
        status, tools = request(base, "/mcp", rpc("tools/list"), result["token"])
        assert status == 200 and "create_task" in [t["name"] for t in tools["result"]["tools"]]


def test_simultaneous_single_use(service):
    invite = service.create_invite()
    with team_server(service, token=secrets.token_urlsafe()) as base:
        barrier = threading.Barrier(10)

        def claim(index):
            barrier.wait(timeout=10)
            return redeem(base, invite["code"], str(index))[0]

        with ThreadPoolExecutor(max_workers=10) as pool:
            assert Counter(pool.map(claim, range(10))) == {201: 1, 403: 9}
    assert service.list_invites()[0]["uses_count"] == len(service.list_member_tokens()) == 1


def test_public_redeem_boundaries_and_permissions(service, monkeypatch):
    keys, static = roster(p="prover", v="verifier", leader="planner")
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    with team_server(service, static) as base:
        for token in keys.values():
            for path, data in ((INVITES, None), (TOKENS, None), (INVITES, {}),
                               (TOKENS + "/missing/revoke", {}), (INVITES + "/missing/revoke", {})):
                assert request(base, path, data, token) == (403, {"error": "admin role required"})
        assert request(base, INVITES)[0] == 401
        assert request(base, REDEEM, {}, origin="https://invalid.example")[0] == 403
        with pytest.raises(HTTPError) as exc:
            urlopen(Request(base + REDEEM, data=b"{}"), timeout=5)
        assert exc.value.code == 415
        with pytest.raises(HTTPError) as exc:
            urlopen(Request(base + REDEEM, data=b"", headers={"Content-Type": "application/json",
                     "Content-Length": str(16 * 1024 * 1024 + 1)}), timeout=5)
        assert exc.value.code == 413
        assert request(base, REDEEM, [1])[0] == 400
        assert redeem(base, " ", "x")[0] == 400
        invite = service.create_invite()
        with service.db.transaction() as conn:
            conn.execute("UPDATE invite_codes SET expires_at=0")
        assert redeem(base, invite["code"], "x") == (403, DENIED)
        for _ in range(15):
            assert redeem(base, "unknown", "x") == (403, DENIED)
        assert redeem(base, "unknown", "x") == (429, {"error": "too many invite attempts; try again later"})


def test_invalid_invite_arguments(service):
    for kwargs in [
        {"max_uses": n} for n in (True, 0, 1.1, 1001)
    ] + [
        {"expires_hours": n} for n in (False, 0, 0.009, 721, float("nan"), float("inf"))
    ] + [
        {"note": "字" * 81}, {"role": "unknown"}, {"roles": ["prover", "planner"]}, {"roles": "verifier"},
    ]:
        with case_context(kwargs=kwargs):
            with pytest.raises(ValueError):
                service.create_invite(**kwargs)
            assert service.list_invites() == []

    for role in ["verifier", "trusted_verifier", "draft_verifier", "admin"]:
        with case_context(role=role):
            with pytest.raises(ValueError):
                service.create_invite(role=role)
            with pytest.raises(ValueError):
                service.create_invite(roles=["prover", role])
            assert service.list_invites() == []


def test_first_and_last_dynamic_credential(service):
    with team_server(service) as base:
        assert request(base, "/api/health")[0] == 200
        assert request(base, INVITES, {})[0] == 403
        code = service.create_invite()["code"]
        status, result = redeem(base, code, "first")
        assert status == 201 and request(base, "/api/health")[0] == 401
        assert request(base, "/api/health", token=result["token"])[0] == 200
        service.revoke_member_token(result["token_id"])
        assert request(base, "/api/health", token=result["token"])[0] == 401
        assert request(base, "/api/health")[0] == 401
    with team_server(service) as base:
        assert request(base, "/api/health")[0] == 401


def test_cli_creates_legacy_host_invite(monkeypatch, capsys):
    code = secrets.token_urlsafe()
    monkeypatch.setattr(cli, "request_json", lambda args, path, data: {"code": code, "role": "planner"})
    base = "https://host.example/team"
    assert cli.main(["invite", "create", "--url", base + "/", "--role", "planner", "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["url"] == base + "/live#invite?code=" + code + "&scope=planner"


def test_cli_management(tmp_path, capsys, monkeypatch):
    shared = secrets.token_urlsafe()
    monkeypatch.setenv("PROOFMESH_TOKEN", shared)
    for source in ["db", "url"]:
        with mock_service(tmp_path / f"{source}.db") as service, team_server(service, token=shared) as base:
            target = ["--url", base] if source == "url" else ["--db", str(tmp_path / f"{source}.db")]

            def run(*args):
                assert cli.main([*args, *target, "--json"]) == 0
                return json.loads(capsys.readouterr().out)

            invite = run("invite", "create", "--role", "planner", "--max-uses", "2", "--note", "hi\x01")
            if source == "url":
                assert invite["url"] == base + "/join#invite?code=" + invite["code"] + "&scope=planner"
            assert invite["roles"] == ["planner"] and invite["note"] == "hi"
            assert run("invite", "list") == [{k: v for k, v in invite.items() if k not in {"code", "url"}}]
            status, personal = redeem(base, invite["code"], "cli-member")
            assert status == 201
            items = run("tokens", "list")
            assert items[0]["token_id"] == personal["token_id"]
            assert len(items) == (2 if source == "url" else 1)
            assert not run("invite", "revoke", invite["invite_id"])["active"]
            assert not run("tokens", "revoke", personal["token_id"])["active"]
            assert request(base, "/api/health", token=personal["token"])[0] == 401


def test_migration_preserves_data_and_tokens(tmp_path):
    path = tmp_path / "legacy.db"
    with closing(sqlite3.connect(path)) as conn:
        conn.execute("""CREATE TABLE tasks (task_id TEXT PRIMARY KEY,module_name TEXT NOT NULL,
                     frozen_statement TEXT NOT NULL,imports TEXT NOT NULL,backend TEXT NOT NULL,
                     status TEXT NOT NULL DEFAULT 'ACTIVE',merged_source TEXT,merge_error TEXT,
                     allowed_imports TEXT NOT NULL DEFAULT '[]',shared_prelude TEXT NOT NULL DEFAULT '')""")
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES(?,?,?,?,?)",
                     ("old", "Conjectures.Demo.EvenSumBound", "True", "[]", "mock"))
        conn.execute("""CREATE TABLE member_presence(member_key TEXT PRIMARY KEY, role TEXT NOT NULL,
            roles TEXT NOT NULL DEFAULT '[]', harness TEXT NOT NULL DEFAULT 'unknown',
            model_id TEXT NOT NULL DEFAULT 'unknown', last_seen_at REAL NOT NULL, last_action TEXT NOT NULL DEFAULT '')""")
        conn.execute("INSERT INTO member_presence(member_key,role,last_seen_at) VALUES('legacy','planner',1)")
        conn.commit()
    with closing(ProofMeshDB(path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        t = service.list_tasks()[0]
        assert (t["owner_planner"], t["co_planners"], t["priority"], t["tags"], t["dispatch_enabled"]) == (
            None, [], 10, [], True)
        assert db.conn.execute("SELECT member_key FROM member_presence").fetchone()[0] == "legacy"
        invite = service.create_invite(expires_hours=None)
        personal = service.redeem_invite(invite["code"], "new")
    with closing(ProofMeshDB(path)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        t = service.list_tasks()[0]
        assert (t["owner_planner"], t["co_planners"], t["priority"], t["tags"], t["dispatch_enabled"]) == (
            None, [], 10, [], True)
        assert service.list_invites()[0]["expires_at"] is None
        assert service.authenticate_dynamic_token(personal["token"]) == ("prover", {"prover"}, "new")


def test_invite_redemption_cannot_grant_trusted_verifier(service):
    code = service.create_invite(role="planner", max_uses=5)["code"]
    for roles in (["trusted_verifier"], ["planner", "trusted_verifier"], ["planner", "verifier", "trusted_verifier"]):
        with pytest.raises(PermissionError, match="does not grant"):
            service.redeem_invite(code, "eager", roles=roles)
    issued = service.redeem_invite(code, "modest", roles=["planner", "prover", "verifier"])
    assert issued["role"] == "planner" and issued["roles"] == ["draft_verifier", "planner"]
    assert not issued["trusted_verifier"]
    assert service.authenticate_dynamic_token(issued["token"]) == ("planner", {"planner", "draft_verifier"}, "modest")
    # Only an explicit admin grant promotes a node to authoritative compute.
    service.set_member_token_trusted(issued["token_id"], True)
    assert service.authenticate_dynamic_token(issued["token"]) == ("planner", {"planner", "trusted_verifier"}, "modest")
    service.set_member_token_trusted(issued["token_id"], False)
    assert service.authenticate_dynamic_token(issued["token"]) == ("planner", {"planner", "draft_verifier"}, "modest")
    # A prover invite still cannot request planner or trusted_verifier.
    prover = service.create_invite(role="prover", max_uses=5)["code"]
    for roles in (["planner"], ["trusted_verifier"], ["prover", "trusted_verifier"]):
        with pytest.raises(PermissionError, match="does not grant"):
            service.redeem_invite(prover, "other", roles=roles)


def test_existing_trusted_token_keeps_authoritative_access(service):
    token = "pm_" + secrets.token_urlsafe(32)
    service.verifier = RemoteVerifier(service.db, "mock")
    with service.db.transaction() as conn:
        conn.execute("""INSERT INTO member_tokens(token_id,token_hash,token_hint,member_id,role,roles,created_at)
                        VALUES('tok_legacy',?,'pm_old…oken','legacy','trusted_verifier',?,0)""",
                     (digest(token), json.dumps(["trusted_verifier"])))
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier)
                        VALUES('authjob','L1','mock','theorem t : True := by trivial',0,'AUTHORITATIVE')""")
    assert service.authenticate_dynamic_token(token) == ("trusted_verifier", {"trusted_verifier"}, "legacy")
    with team_server(service) as base:
        status, claimed = request(base, "/api/verifiers/jobs/claim", dict(worker_id="legacy", backend="mock"), token)
        assert status == 200 and claimed["job"]["job_id"] == "authjob"


def test_static_token_map_requires_private_permissions(tmp_path, monkeypatch):
    payload = {secrets.token_urlsafe(): {"role": "prover", "member_id": "alice"}}
    path = tmp_path / "members.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    native = sys.platform
    if native != "win32":
        path.chmod(0o600)
    assert static_token_map(path) == payload
    # The environment variable carries no file permissions to check.
    monkeypatch.setenv("PROOFMESH_TOKENS", json.dumps(payload))
    assert static_token_map(None) == payload
    if native != "win32":
        path.chmod(0o644)
    with monkeypatch.context() as posix:
        posix.setattr(sys, "platform", "linux")
        with pytest.raises(ValueError, match="chmod 600"):
            static_token_map(path)
        assert static_token_map(None) == payload
