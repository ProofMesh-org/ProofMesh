"""Task-wide notes across service, MCP, REST, CLI, and database upgrades."""

import json
import secrets
import sqlite3
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing

import pytest

from test_v28_p0_security_2_4 import peer_value

from proofmesh import cli
from proofmesh.db import NOTE_KINDS, SCHEMA, ProofMeshDB, touch_presence
from proofmesh.service import PEER_POLICY, ProofMeshService, authenticated_as
from proofmesh.verifier import Verifier
from test_mcp_and_merger import rpc
from test_v02_ops import team_server
from test_v03_planner_and_flex import call, success
from test_v20a_multi_planner_dispatch import roster, task
from test_v23_invites_and_hot_tokens import request


@pytest.fixture
def service(tmp_path):
    with closing(ProofMeshDB(tmp_path / "notes.db")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task(**task("tree", count=2))
        svc.create_task(**task("other"))
        yield svc


def unpack_notes(response):
    delimiter = response["untrusted_data_delimiter"]
    notes = []
    for note in response["notes"]:
        if note["authority"] != "authoritative":
            assert note["content"].startswith(f"<{delimiter}>\n")
            note = dict(note, content=peer_value(note["content"]))
        notes.append(note)
    return notes


def test_mcp_bulletin_crosses_siblings_and_paginates(service, monkeypatch):
    now = time.time()
    monkeypatch.setattr(time, "time", lambda: now)
    keys, tokens = roster(bob="prover", alice="planner")
    with team_server(service, tokens) as base:
        for key in keys.values():
            _, catalog = request(base, "/mcp", rpc("tools/list"), key)
            schemas = {tool["name"]: tool["inputSchema"] for tool in catalog["result"]["tools"]}
            assert schemas["post_note"]["required"] == ["task_id", "content"]
            fields = schemas["list_notes"]["properties"]
            assert fields["limit"] == dict(type="integer", minimum=1, maximum=50, default=20)
            assert fields["since_id"] == dict(type="integer", minimum=0)
            assert fields["kind"]["enum"] == schemas["post_note"]["properties"]["kind"]["enum"] == list(NOTE_KINDS)
        empty = success(base, keys["bob"], "list_notes", task_id="tree")
        assert unpack_notes(empty) == [] and empty["latest_note_id"] == 0 and empty["peer_policy"] == PEER_POLICY
        notes = []
        for i in range(21):
            now += 15
            kind = "proof_idea" if i % 2 else "question"
            note = success(base, keys["bob"], "post_note", task_id="tree", node_id="tree0",
                           agent_id="bob:window", kind=kind, content=f"hint {i}")["note"]
            assert note == dict(note_id=note["note_id"], task_id="tree", node_id="tree0", author_member="bob",
                                author_role="prover", kind=kind, authority="untrusted_peer",
                                content=f"hint {i}", created_at=note["created_at"])
            notes.append(note)
        assert call(base, keys["bob"], "post_note", task_id="tree", content="x",
                    kind="planner_broadcast")["error"]["code"] == -32003
        broadcast = success(base, keys["alice"], "post_note", task_id="tree", content="clarification",
                            kind="planner_broadcast")["note"]
        notes.append(broadcast)
        assert broadcast["authority"] == "authoritative" and broadcast["node_id"] is None
        foreign = service.post_note("other", "another task")["note"]
        first = success(base, keys["bob"], "list_notes", task_id="tree", since_id=0, limit=3)
        assert unpack_notes(first) == notes[:3] and first["latest_note_id"] == broadcast["note_id"]
        assert unpack_notes(success(base, keys["bob"], "list_notes", task_id="tree", since_id=notes[2]["note_id"],
                       limit=3, kind="proof_idea", node_id="tree0")) == notes[3:8:2]
        assert unpack_notes(success(base, keys["bob"], "list_notes", task_id="tree", kind="question", limit=2)) == notes[18:21:2]
        assert success(base, keys["bob"], "list_notes", task_id="tree", since_id=foreign["note_id"])["notes"] == []
        direct = success(base, keys["bob"], "claim_node", agent_id="bob", node_id="tree1", model_id="gpt-5.4")
        auto = success(base, keys["bob"], "claim_next_node", agent_id="bob:next", task_ids=["tree"], model_id="gpt-5.4")
        assert auto["node_id"] == "tree0"
        for claim in (direct, auto):
            assert claim["task_id"] == "tree"
            assert claim["task_bulletin"] == [broadcast] and claim["untrusted_notes_count"] == 21
            assert claim["peer_data_policy"] == PEER_POLICY
            assert "UNTRUSTED_PEER_DATA" in PEER_POLICY
        overview = success(base, keys["alice"], "get_task_overview", task_id="tree")
        assert unpack_notes(dict(overview, notes=overview["recent_notes"])) == notes[-20:]
        assert service.get_cluster_live()["recent_activity"]["recent_notes"] == [foreign, *notes[:-20:-1]]


def test_rest_roles_and_public_redaction(service, monkeypatch):
    monkeypatch.setenv("PROOFMESH_PUBLIC_DASHBOARD", "1")
    keys, tokens = roster(bob="prover", alice="planner", ops="admin", worker="verifier")
    static = secrets.token_hex(24)
    tokens[static] = tokens.pop(keys["alice"])
    keys["alice"] = static
    path = "/api/tasks/tree/notes"
    with team_server(service, tokens) as base:
        for key, expected in ((None, 401), (keys["worker"], 403)):
            for body in (None, {"content": "test"}):
                assert request(base, path, body, key)[0] == expected
        for member, role in (("bob", "prover"), ("alice", "planner"), ("ops", "admin")):
            key = keys[member]
            status, result = request(base, path, dict(content="scope", node_id="tree0", agent_id="alias"), key)
            assert status == 201
            note = result["note"]
            assert (note["author_role"], note["author_member"]) == (role, member)
            assert note["authority"] == ("untrusted_peer" if role == "prover" else "authoritative")
            query = f"?node_id=tree0&kind=mathlib_tip&limit=1&since_id={note['note_id'] - 1}"
            assert unpack_notes(request(base, path + query, token=key)[1]) == [note]
            assert request(base, path, dict(content="broadcast", kind="planner_broadcast"), key)[0] == (
                403 if role == "prover" else 201)
        for data in (dict(content="idea", authority="authoritative"), dict(content="idea", author_role="admin")):
            assert request(base, path, data, keys["bob"])[0] == 400
        for query in ("?limit=0", "?limit=n", "?since_id=-1", "?kind=unknown", "?limit=1&limit=2"):
            assert request(base, path + query, token=keys["ops"])[0] == 400
        for secret in (static, keys["ops"], service.create_invite()["code"],
                       "pm_" + secrets.token_urlsafe(32), "pmi_" + secrets.token_urlsafe(18)):
            for content in ("prefix " + secret, secret[:2] + "\u200b" + secret[2:]):
                status, error = request(base, path, dict(content=content), keys["bob"])
                assert status == 400 and secret not in str(error)
                rejected = call(base, keys["ops"], "post_note", task_id="tree", content=content)
                assert rejected["result"]["isError"] and secret not in str(rejected)
        # A newly configured static credential may match text already in a persisted note.
        with service.db.transaction() as conn:
            conn.execute("UPDATE task_notes SET content=? WHERE note_id=1", ("old " + static,))
            assert conn.execute("SELECT count(*) FROM task_notes").fetchone()[0] == 5
        for key in (None, keys["bob"]):
            status, live = request(base, "/api/cluster/live", token=key)
            assert status == 200 and static not in json.dumps(live)
            if key:
                assert live["recent_activity"]["recent_notes"][-1]["content"] == "old [redacted]"
            else:
                assert live["recent_activity"]["recent_notes"] == []
                assert live["recent_activity"]["recent_notes_count"] == 5


def test_validation_and_atomic_capacity(service, tmp_path):
    note = service.post_note("tree", "  提\u202e示\x00\n第二行  ", node_id="", agent_id="Ada:2")["note"]
    assert (note["content"], note["node_id"], note["author_member"]) == ("提示\n第二行", None, "Ada")
    assert service.db.conn.execute("SELECT last_action FROM member_presence WHERE member_key='Ada'").fetchone()[0] == "post_note"
    with authenticated_as("verifier", "worker"), pytest.raises(PermissionError):
        service.post_note("tree", "test")
    with pytest.raises(KeyError):
        service.post_note("missing", "test")
    with pytest.raises(KeyError):
        service.list_notes("missing")
    for node, error in (("unseen", KeyError), ("otherRoot", ValueError), ([], ValueError)):
        with pytest.raises(error):
            service.post_note("tree", "test", node_id=node)
        with pytest.raises(error):
            service.list_notes("tree", node_id=node)
    for content in (None, "", " \u200b ", 12, "α" * 1025):
        with pytest.raises(ValueError):
            service.post_note("tree", content)
    with pytest.raises(ValueError):
        service.post_note("tree", "test", kind="invalid")
    for params in (dict(limit=True), dict(limit=51), dict(limit=None), dict(since_id=False),
                   dict(since_id=1.5), dict(since_id=-1), dict(kind="")):
        with pytest.raises(ValueError):
            service.list_notes("tree", **params)
    assert service.list_notes("tree", since_id=2**80)["notes"] == []
    assert service.post_note("tree", "α" * 1024)["note"]["author_member"] == "planner"
    for _ in range(497):
        service.post_note("tree", "idea")
    with closing(ProofMeshDB(tmp_path / "notes.db")) as second, ThreadPoolExecutor(2) as clients:
        def append(svc):
            try:
                return svc.post_note("tree", "last")["ok"]
            except ValueError as exc:
                return str(exc)
        results = list(clients.map(append, (service, ProofMeshService(second, Verifier("mock")))))
        assert True in results and "task bulletin note limit reached" in results
    assert service.post_note("other", "independent")["ok"]


def test_cli_local_and_http(service, tmp_path, capsys, monkeypatch):
    keys, tokens = roster(bob="prover")
    monkeypatch.setenv("PROOFMESH_TOKEN", keys["bob"])
    with team_server(service, tokens) as base:
        source, author = ["--db", str(tmp_path / "notes.db")], "planner"
        opts = [*source, "--task-id", "tree", "--kind", "blocker", "--node-id", "tree0", "--json"]
        assert cli.main(["notes", "post", *opts, "--content", "需要引理"]) == 0
        note = json.loads(capsys.readouterr().out)["note"]
        assert note["author_member"] == author and note["content"] == "需要引理"
        assert cli.main(["notes", "list", *opts, "--limit", "1", "--since-id", str(note["note_id"] - 1)]) == 0
        assert unpack_notes(json.loads(capsys.readouterr().out)) == [note]
        static = secrets.token_hex(24)
        monkeypatch.setenv("PROOFMESH_TOKENS", json.dumps({static: {"role": "prover", "member_id": "x"}}))
        assert cli.main(["notes", "post", "--db", str(tmp_path / "notes.db"),
                         "--task-id", "tree", "--content", static]) == 1
        error = capsys.readouterr().err
        assert "credential" in error and static not in error


def test_migration_preserves_task_notes_and_presence(tmp_path):
    path = tmp_path / "existing.db"
    before, _, rest = SCHEMA.partition("CREATE TABLE IF NOT EXISTS task_notes")
    legacy = before + "CREATE TABLE IF NOT EXISTS nodes" + rest.split("CREATE TABLE IF NOT EXISTS nodes", 1)[1]
    with closing(sqlite3.connect(path)) as conn:
        conn.executescript(legacy)
        conn.execute("DROP TABLE member_presence")
        assert not conn.execute("SELECT 1 FROM sqlite_master WHERE name='member_presence'").fetchone()
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) VALUES(?,?,?,?,?)",
                     ("old", "Conjectures.Demo.EvenSumBound", "True", "[]", "mock"))
        conn.commit()
        assert not conn.execute("SELECT name FROM sqlite_master WHERE name='task_notes'").fetchone()
    with closing(ProofMeshDB(path)) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        assert svc.get_task_overview("old")["recent_notes"] == []
        note = svc.post_note("old", "preserved")["note"]
        with db.transaction() as conn:
            touch_presence(conn, "member", role="prover", harness="codex", model_id="m", now=1)
    with closing(ProofMeshDB(path)) as db:
        assert "task_notes_task" in {r["name"] for r in db.conn.execute("PRAGMA index_list(task_notes)")}
        assert ProofMeshService(db, Verifier("mock")).list_notes("old")["notes"] == [note]
        with db.transaction() as conn:
            touch_presence(conn, "member", role="prover", model_id="unknown", action="renew_lease", now=2)
            [row] = conn.execute("SELECT * FROM member_presence WHERE member_key='member'").fetchall()
            assert (row["last_seen_at"], row["harness"], row["model_id"], row["last_action"]) == (2, "codex", "m", "renew_lease")
