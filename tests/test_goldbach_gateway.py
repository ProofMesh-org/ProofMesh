import base64
import errno
import io
import json
import os
import secrets
import subprocess
from types import SimpleNamespace
from urllib.parse import urlsplit

import pytest

from proofmesh import goldbach_gateway as gw
from proofmesh.certificates import CertificateQueue
from proofmesh.goldbach_host import gateway_report
from proofmesh.service import record
from proofmesh.verifier import VerifyResult
from suite_helpers import mock_service
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v23_invites_and_hot_tokens import request


GAP = dict(id="L-demo-even", module="Conjectures.Demo.Even", file="lean/Conjectures/Demo/Even.lean",
           imports=[], statement="True", depth=2)


def git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


def mock_catalogue_fetch(monkeypatch, fetch):
    build_opener = gw.build_opener

    def build_test_opener(*handlers):
        opener = build_opener(*handlers)

        def open_request(request, timeout):
            url = request if isinstance(request, str) else request.get_full_url()
            if url.startswith(gw.SITE + "/"):
                return fetch(url, timeout)
            host = urlsplit(url).hostname
            assert host == "127.0.0.1", f"unexpected HTTP request to host {host!r}"
            return opener.open(request, timeout=timeout)

        return SimpleNamespace(open=open_request)

    # Catalogue responses are synthetic. Host requests still go to the test server.
    monkeypatch.setattr(gw, "build_opener", build_test_opener)


def test_admin_policy_and_permissions(tmp_path):
    keys, tokens = roster(lead="admin", planner="planner", peer="prover")
    path = tmp_path / "settings"
    with mock_service(tmp_path / "test.db") as svc, team_server(svc, tokens, admin_settings_file=path) as base:
        for member in ("planner", "peer"):
            assert request(base, gw.API, token=keys[member])[0] == 403
            assert request(base, gw.API + "/report", {"jobs": []}, keys[member])[0] == 403
        key = keys["lead"]
        assert request(base, gw.API, token=key)[1]["mode"] == "disabled"
        for field, old, new in (("goldbach_account", "", "ProofTeam"),
                                ("goldbach_claim_mode", "disabled", "on_progress")):
            assert request(base, "/api/admin/settings", dict(key=field, value=new, expected=old), key)[0] == 200
        assert json.loads(path.read_text()) == dict(goldbach_account="ProofTeam", goldbach_claim_mode="on_progress")
        assert request(base, "/api/admin/settings", dict(key="goldbach_account", value="../bad", expected="ProofTeam"), key)[0] == 400
        svc.create_task(**gw.contract(GAP))
        assert request(base, gw.API, token=key)[1]["candidates"] == []
        with svc.db.transaction() as conn:
            conn.execute("UPDATE nodes SET status='VERIFIED'")
            conn.execute("UPDATE tasks SET status='PREFLIGHT_PASSED',merged_source='mock'")
        assert request(base, gw.API + "/" + GAP["id"], token=key)[1]["source"] is None
        assert request(base, gw.API, token=key)[1]["candidates"] == []
        assert request(base, gw.API + "/report", {"jobs": []}, key)[0] == 200
        assert request(base, "/api/admin/overview", token=key)[1]["gateway"]["jobs"] == []


def test_kproof_format_requires_an_enabled_certificate_queue(tmp_path):
    key = secrets.token_urlsafe()
    settings = tmp_path / "settings.json"
    field = "goldbach_submit_format"
    route = "/api/admin/settings"
    with mock_service(tmp_path / "host.db") as svc:
        with team_server(svc, token=key, admin_settings_file=settings) as base:
            controls = request(base, route, token=key)[1]["controls"]
            control, = [c for c in controls if c["key"] == field]
            assert list(control["choices"]) == ["source"]
            code, error = request(base, route, dict(key=field, value="kproof", expected="source"), key)
            assert code == 400 and "证书队列" in error["error"]
            assert not settings.exists()
        settings.write_text(json.dumps({field: "kproof"}))
        svc.create_task(**gw.contract(GAP))
        with svc.db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean',status='MERGED',merge_version=2,merged_source='toy'")
            conn.execute("""INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,
                            created_at,status) VALUES(?,2,'fixture','fixture','{}',0,'READY')""", (GAP["id"],))
        with team_server(svc, token=key, admin_settings_file=settings) as base:
            assert request(base, gw.API, token=key)[1]["submit_format"] == "kproof"
            endpoint = gw.API + "/" + GAP["id"]
            assert request(base, endpoint, token=key)[1]["source"] is None
            controls = request(base, route, token=key)[1]["controls"]
            control, = [c for c in controls if c["key"] == field]
            assert control["value"] == "kproof" and control["disabled_choices"] == ["kproof"]
            assert request(base, route, dict(key=field, value="source", expected="kproof"), key)[0] == 200
            assert request(base, endpoint, token=key)[1]["source"] == "toy"

        settings.write_text(json.dumps({field: "kproof"}))
        svc.verifier.certificates = CertificateQueue(SimpleNamespace(db=svc.db))
        with team_server(svc, token=key, admin_settings_file=settings) as base:
            assert request(base, gw.API, token=key)[1]["submit_format"] == "kproof"


def test_failed_preflight_accepts_only_a_current_ready_certificate(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    ident = GAP["id"]
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.verifier.certificates = CertificateQueue(SimpleNamespace(db=svc.db))
        svc.create_task(**gw.contract(GAP))
        source = "theorem demo : True := by trivial"
        with svc.db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean',status='MERGED',merge_version=2,merged_source=?", (source,))
            conn.execute("""INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,created_at)
                            VALUES(?,2,'fixture','fixture','{}',0)""", (ident,))
        monkeypatch.setattr(svc.verifier, "preflight", lambda *a, **kw:
                            VerifyResult(False, True, ["type mismatch"], "type mismatch", "", 0, None, "docker", True))
        assert not svc.run_preflight(ident)["ok"]

        def snapshot():
            code, task = request(base, gw.API + "/" + ident, token=token)
            assert code == 200 and task["status"] == "PREFLIGHT_FAILED"
            return task["source"]

        assert snapshot() is None
        with svc.db.transaction() as conn:
            conn.execute("UPDATE certificate_jobs SET status='READY'")
        assert snapshot() == source
        with svc.db.transaction() as conn:
            conn.execute("UPDATE tasks SET merge_version=3")
        assert snapshot() is None


@pytest.fixture
def official_repo(tmp_path, monkeypatch):
    repo = tmp_path / "official"
    repo.mkdir()
    git(repo, "init", "-q", "-b", "main")
    git(repo, "config", "user.name", "Test")
    git(repo, "config", "user.email", "test@example.invalid")
    (repo / "research").mkdir()
    (repo / "research/gaps.json").write_text(json.dumps({"gaps": [GAP]}))
    (repo / "research/problems.json").write_text("{}")
    for name in ("tools/goldbach.py", "lean/Migrated/Unrelated.lean", "lean/Conjectures/Demo/Unrelated.lean"):
        path = repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("# fixture\n")
    git(repo, "add", "research", "tools", "lean")
    git(repo, "commit", "-qm", "fixture")
    # Use the synthetic upstream directly without changing the process Git configuration.
    monkeypatch.setattr(gw, "UPSTREAM", repo.as_uri())
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": GAP["id"]}])
    return repo


@pytest.mark.parametrize(("mode", "interruption", "submit_format"), [
    ("before_submit", "after", "source"), ("on_progress", "after", "source"),
    ("before_submit", "partial", "source"), ("before_submit", "replanned", "source"),
    ("before_submit", "partial", "kproof"), ("before_submit", "replanned", "kproof"),
    ("before_submit", "format_switch", "source"), ("before_submit", "format_switch", "kproof"),
    ("before_submit", "registered_format_switch", "source"),
])
def test_sync_claim_commit_submit_and_restart(tmp_path, monkeypatch, official_repo, mode, interruption, submit_format):
    repo, state = official_repo, tmp_path / "state"
    state.mkdir(mode=0o700)
    calls = []
    submitted = False
    claims_closed = False
    replanned = False
    expected_format = submit_format

    artifact = gw.KPROOF_MAGIC + b"test certificate"

    def official(checkout, argv, env=None, *, certificate=None):
        nonlocal submitted, replanned
        cmd = argv[0]
        if argv == ["submit", "--help"]:
            if interruption == "replanned" and not replanned:
                with svc.db.transaction() as conn:
                    conn.execute("UPDATE tasks SET status='ACTIVE',merged_source=NULL")
                replanned = True
            return "--harness {codex,other,unknown}"
        calls.append(cmd)
        if cmd == "catalogue-status":
            return json.dumps({"catalogue_revision": git(repo, "rev-parse", "HEAD"),
                               "gaps": [dict(id=GAP["id"], proved=False, generated=True, claims_closed=claims_closed, statement_sha256="revision")]})
        lease = checkout / ".git/goldbach-lease.json"
        if cmd == "claim":
            assert (checkout / "tools/goldbach.py").is_file()
            assert (checkout / ".git/objects/info/alternates").is_file()
            assert not (checkout / "lean/Migrated").exists()
            assert not (checkout / "lean/Conjectures/Demo/Unrelated.lean").exists()
            assert git(checkout, "status", "--porcelain", "--untracked-files=all") == ""
            git(checkout, "switch", "-qc", "fixture")
            gw.save(lease, dict(gap=GAP, handle="Team", branch="fixture"))
        elif cmd == "submit":
            assert ("--no-kproof" in argv) == (expected_format == "source")
            if expected_format == "kproof":
                path, source_sha, proof_sha = certificate
                assert path.read_bytes() == artifact
                assert source_sha == gw.digest((checkout / GAP["file"]).read_bytes())
                assert proof_sha == gw.digest(artifact)
            assert git(checkout, "diff", "--name-status", "-z", "main..HEAD") == f"A\0{GAP['file']}\0"
            assert git(checkout, "status", "--porcelain", "--untracked-files=all") == ""
            if interruption == "partial" and calls.count("submit") == 1:
                gw.save(lease, {**gw.read(lease), "requested": {"uploaded": True, "submission_id": "older", "head": "previous"}})
                raise gw.GatewayError("interrupted before upload")
            if interruption in {"format_switch", "registered_format_switch"} and calls.count("submit") == 1:
                raise gw.GatewayError("interrupted before finishing upload")
            gw.save(lease, {**gw.read(lease), "requested": dict(uploaded=True, head=git(checkout, "rev-parse", "HEAD"),
                                                                submission_id="receipt")})
            submitted = True
            if interruption in ("after", "replanned"):
                raise gw.GatewayError("simulated interruption after upload")
        else:
            assert cmd == "status"
            if not submitted:
                remote_state = "working" if interruption == "format_switch" else "submitted"
                return json.dumps(dict(gap=GAP["id"], kind="prove", handle="Team", state=remote_state,
                                       submission_id=None if remote_state == "working" else "receipt"))
            return json.dumps(dict(gap=GAP["id"], kind="prove", handle="Team", state="accepted", submission_id="receipt", published_sha="a"*40))

    monkeypatch.setattr(gw, "official", official)
    monkeypatch.setattr(gw, "account_env", lambda *a: {})
    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.verifier.certificates = CertificateQueue(SimpleNamespace(db=svc.db))
        args = SimpleNamespace(url=base, token=token, state=state, repo=repo)
        assert gw.sync(args) == gw.sync(args) == 0
        assert len(svc.list_tasks()) == 1
        gateway = gw.Gateway(args)
        def setting(key, old, new):
            assert request(base, "/api/admin/settings", dict(key=key, value=new, expected=old), token)[0] == 200
        setting("goldbach_account", "", "Team")
        setting("goldbach_claim_mode", "disabled", mode)
        if submit_format == "kproof":
            setting("goldbach_submit_format", "source", submit_format)

        def complete_certificate(version, source):
            with svc.db.transaction() as conn:
                conn.execute("""INSERT INTO certificate_jobs (task_id, merge_version, source_sha256, baseline_id,
                    baseline_json, created_at, artifact, artifact_sha256, dependency_json, status)
                    VALUES (?, ?, ?, 'fixture', '{}', 0, ?, ?, '[]', 'READY')
                    ON CONFLICT(task_id) DO UPDATE SET merge_version=excluded.merge_version,
                    source_sha256=excluded.source_sha256""",
                             (GAP["id"], version, gw.digest(source.encode()), artifact, gw.digest(artifact)))
        with svc.db.transaction() as conn:
            conn.execute("UPDATE tasks SET backend='lean'")
            conn.execute("UPDATE nodes SET status='LEASED'")
        gateway.cycle()
        assert "claim" not in calls
        with svc.db.transaction() as conn:
            conn.execute("UPDATE nodes SET status='DECOMPOSED'")
            root = conn.execute("SELECT node_id FROM nodes").fetchone()[0]
            record(conn, root, 0, VerifyResult(True, True, [], "", "", 1, 1, "lean", True, ""))
        gateway.cycle()
        assert calls.count("claim") == int(mode == "on_progress")
        if mode == "on_progress":
            setting("goldbach_account", "Team", "Other")
        with svc.db.transaction() as conn:
            conn.execute("UPDATE tasks SET status='PREFLIGHT_PASSED',merge_version=1,merged_source='fixture'")
            record(conn, root, 0, VerifyResult(True, True, [], "", "", 1, 1, "docker", True, ""), tier="L2")
        if mode == "on_progress":
            gateway.cycle()
            assert "submit" not in calls
            setting("goldbach_account", "Other", "Team")
        if submit_format == "kproof":
            complete_certificate(0, "stale")
            gateway.cycle()
            assert "submit" not in calls
            complete_certificate(1, "fixture")
        gateway.cycle()
        if interruption == "replanned":
            assert calls.count("submit") == 0
            with svc.db.transaction() as conn:
                conn.execute("UPDATE tasks SET status='PREFLIGHT_PASSED',merge_version=2,merged_source='revised'")
            if submit_format == "kproof":
                complete_certificate(2, "revised")
            gateway.cycle()
        assert calls.count("submit") == 1 and gateway.jobs[GAP["id"]]["state"] == "submitting"
        if interruption == "partial":
            claims_closed = True
            assert gw.sync(args) == 0
            assert svc.get_task_overview(GAP["id"])["catalogue_paused"]
        restarted = gw.Gateway(args)
        if interruption in {"format_switch", "registered_format_switch"}:
            new_format = "kproof" if submit_format == "source" else "source"
            setting("goldbach_submit_format", submit_format, new_format)
            setting("goldbach_claim_mode", mode, "disabled")
            restarted.cycle()
            assert calls.count("submit") == 1
            setting("goldbach_claim_mode", "disabled", mode)
            if interruption == "format_switch":
                expected_format = new_format
                if new_format == "kproof":
                    restarted.cycle()
                    assert calls.count("submit") == 1
                    assert restarted.jobs[GAP["id"]]["state"] == "submitting"
                    complete_certificate(1, "fixture")
        restarted.cycle()
        restarted.cycle()
        assert calls.count("submit") == (2 if interruption in {"partial", "format_switch", "registered_format_switch"} else 1)
        assert calls.count("claim") == 1
        assert not restarted.checkout_path(GAP["id"]).exists()
        report = request(base, "/api/admin/overview", token=token)[1]["gateway"]["jobs"][0]
        assert report["state"] == "accepted" and report["version"] == (2 if replanned else 1) and report["published_sha"] == "a"*40


def test_official_cli_adapter_cannot_upload_without_the_certificate(tmp_path):
    tools = tmp_path / "tools"
    tools.mkdir()
    (tools / "goldbach.py").write_text("""
import hashlib
from pathlib import Path

def try_export_local_kproof(*args):
    raise AssertionError("The verified certificate should be reused")

def desk(operation, body):
    Path("uploaded").write_text(body["kproof_sha256"])

def main():
    candidate = Path("certificate.tmp")
    try_export_local_kproof(Path.cwd(), {}, "prove", candidate)
    desk("submit", {"source_sha256": "source", "kproof_sha256": hashlib.sha256(candidate.read_bytes()).hexdigest()})
""")
    artifact = tmp_path / "incoming"
    artifact.write_bytes(gw.KPROOF_MAGIC + b"test")
    sha = gw.digest(artifact.read_bytes())
    with pytest.raises(gw.GatewayError, match="official submit failed"):
        gw.official(tmp_path, ["submit"], certificate=(artifact, "source", "wrong"))
    assert not (tmp_path / "uploaded").exists()
    gw.official(tmp_path, ["submit"], certificate=(artifact, "source", sha))
    assert (tmp_path / "uploaded").read_text() == sha

def test_official_license_comment_is_preserved_in_merged_prelude():
    comment = "/- Copyright (c) the author. Apache-2.0. -/"
    payload = gw.contract({**GAP, "statement": "(\n" + comment + "\nTrue\n)"})
    assert payload["shared_prelude"] == comment
    assert payload["frozen_statement"] == "(\n\nTrue\n)"
    with pytest.raises(ValueError):
        gw.contract({**GAP, "statement": "True /- unclosed"})

def test_contract_includes_implicit_mathlib_and_accepts_legacy_imports():
    payload = gw.contract({**GAP, "imports": ["ResearchSupport.GRH"]})
    assert payload["imports"] == ["Mathlib", "ResearchSupport.GRH"]
    assert gw.matches({**payload, "imports": ["ResearchSupport.GRH"]}, payload)
    assert not gw.matches({**payload, "imports": ["Mathlib"]}, payload)


def test_gateway_pins_configured_gh_identity(monkeypatch, tmp_path):
    monkeypatch.delenv("GH_TOKEN", raising=False)
    monkeypatch.delenv("GITHUB_TOKEN", raising=False)
    monkeypatch.setenv("GH_HOST", "example.invalid")
    credential = secrets.token_urlsafe()
    calls = []

    def gh(repo, args, env):
        calls.append(args[1])
        if args[1] == "auth":
            assert args[-2:] == ["--user", "Team"]
            return credential
        assert env["GH_TOKEN"] == credential and env["GH_HOST"] == "github.com"
        return "team"

    monkeypatch.setattr(gw, "command", gh)
    assert gw.account_env(tmp_path, "Team")["GH_TOKEN"] == credential
    assert calls == ["auth", "api"]


def test_stale_local_lease_does_not_block_other_work(tmp_path, monkeypatch):
    first, second, third = ("L-demo-" + n for n in ("one", "two", "three"))
    gw.save(tmp_path / "catalogue.json", {i: {"inactive": False, "gap": {"depth": 2}} for i in (first, second, third)})
    jobs = {first: dict(state="claimed", account="Team", updated=0, version=0, published_sha="", submission_id="")}
    gw.save(tmp_path / "jobs.json", jobs)
    gateway = gw.Gateway(SimpleNamespace(state=tmp_path))
    monkeypatch.setattr(gateway, "policy", lambda: dict(mode="on_progress", account="Team", candidates=[first, second, third]))
    monkeypatch.setattr(gw, "request_json", lambda *args: None)
    attempted = []

    def step(i):
        attempted.append(i)
        if i == second:
            gateway.record(i, **{**jobs[first], "state": "claiming"})
            raise gw.DeskBusy("fleet limit")

    monkeypatch.setattr(gateway, "step", step)
    gateway.cycle()
    assert attempted == [first, second]
    gateway.cycle()
    assert attempted == [first, second, first]

@pytest.mark.parametrize("remote", ["expired", "released"])
def test_desk_closes_a_lease_even_after_task_leaves_catalogue(tmp_path, monkeypatch, remote):
    ident = GAP["id"]
    gw.save(tmp_path / "catalogue.json", {})
    gw.save(tmp_path / "jobs.json", {ident: dict(state="claimed", account="Team", updated=0, version=0,
                                                 published_sha="", submission_id="")})
    gateway = gw.Gateway(SimpleNamespace(state=tmp_path, repo=tmp_path, token=secrets.token_urlsafe()))
    checkout = gateway.checkout_path(ident)
    (checkout / ".git").mkdir(parents=True)
    gw.save(checkout / ".git/goldbach-lease.json", {})
    def official(repo, argv, env):
        assert argv == ["status", "--json"]
        return json.dumps(dict(gap=ident, kind="prove", handle="Team", state=remote))
    monkeypatch.setattr(gw, "account_env", lambda *a: {})
    monkeypatch.setattr(gw, "official", official)
    gateway.step(ident)
    assert gw.read(tmp_path / "jobs.json")[ident]["state"] == remote
    assert not checkout.exists()


@pytest.mark.parametrize("binding", [None, *gw.LEASE_FILES])
def test_failed_claim_cleans_only_unbound_checkout(desk, monkeypatch, binding):
    checkouts = []

    def fail_claim(repo, argv, env):
        assert argv[0] == "claim"
        checkouts.append(repo)
        if binding:
            gw.save(repo / ".git" / binding, {})
        raise gw.GatewayError("claim failed")

    monkeypatch.setattr(gw, "official", fail_claim)
    assert desk.cycle()["state"] == "blocked"
    assert checkouts[0].exists() == bool(binding)


def test_cycle_sweeps_terminal_and_old_attempts_only(tmp_path, monkeypatch):
    state = tmp_path / "state"
    state.mkdir()
    outside = tmp_path / "outside"
    outside.mkdir()
    gw.save(state / "catalogue.json", {})
    gw.save(state / "jobs.json", {
        ident: dict(state=status, attempt=attempt, account="Team", updated=0, version=0,
                    submission_id="", published_sha="")
        for ident, status, attempt in [
            ("L-closed", "accepted", 1), ("L-active", "claimed", 1),
            (str(outside), "expired", 0), ("..", "accepted", 0),
        ]
    })
    for name in ("L-closed", "L-closed.1", "L-active", "L-active.1"):
        (state / name / ".git").mkdir(parents=True)
        gw.save(state / name / ".git/goldbach-lease.json", {})
    pack = state / "L-closed.1/.git/objects/pack"
    pack.mkdir(parents=True)
    ro_file = pack / "pack-fixture.idx"
    ro_file.write_bytes(b"pack")
    os.chmod(ro_file, 0o444)
    os.chmod(pack, 0o555)
    gateway = gw.Gateway(SimpleNamespace(state=state))
    monkeypatch.setattr(gateway, "policy", lambda: dict(mode="disabled", account="", candidates=[]))
    monkeypatch.setattr(gateway, "step", lambda ident: None)
    monkeypatch.setattr(gw, "request_json", lambda *args: None)
    gateway.cycle()
    assert {path.name for path in state.iterdir() if path.is_dir()} == {"L-active.1"}
    assert outside.is_dir()


def test_cycle_preserves_symlink_checkout_and_target(tmp_path, monkeypatch):
    state = tmp_path / "state"
    state.mkdir()
    outside = tmp_path / "outside"
    (outside / ".git").mkdir(parents=True)
    sentinel = outside / ".git/goldbach-lease.json"
    gw.save(sentinel, {"keep": True})
    link = state / "L-link"
    try:
        link.symlink_to(outside, target_is_directory=True)
    except NotImplementedError as exc:
        pytest.skip(f"directory symlinks unavailable: {exc}")
    except OSError as exc:
        if getattr(exc, "winerror", None) == 1314 or exc.errno in {errno.ENOSYS, errno.EOPNOTSUPP}:
            pytest.skip(f"directory symlinks unavailable: {exc}")
        raise
    gw.save(state / "catalogue.json", {})
    gw.save(state / "jobs.json", {
        "L-link": dict(state="released", attempt=0, account="Team", updated=0, version=0,
                       submission_id="", published_sha=""),
    })
    gateway = gw.Gateway(SimpleNamespace(state=state))
    monkeypatch.setattr(gateway, "policy", lambda: dict(mode="disabled", account="", candidates=[]))
    monkeypatch.setattr(gateway, "step", lambda ident: None)
    monkeypatch.setattr(gw, "request_json", lambda *args: None)
    gateway.cycle()
    assert link.is_symlink()
    assert link.resolve() == outside.resolve()
    assert gw.read(sentinel) == {"keep": True}


@pytest.fixture
def desk(tmp_path, monkeypatch, official_repo):
    ident = GAP["id"]
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe())
    gw.save(tmp_path / "catalogue.json", {ident: dict(gap=GAP, root="root", problem="goldbach", inactive=False)})
    task = dict(**gw.contract(GAP), account="First", mode="on_progress", root="root",
                source=None, progress=True, backend="lean", merge_version=0)
    remote = dict(gap=ident, kind="prove", handle="First", state="working")
    claims, uploads, reports, formats = [], [], [], []
    default_artifact = gw.KPROOF_MAGIC + b"toy certificate"

    def host(args, endpoint, payload=None):
        if endpoint == gw.API:
            return dict(account=task["account"], mode=task["mode"], candidates=[ident])
        path, _, query = endpoint.partition("?submit_format=")
        if path == gw.API + "/" + ident:
            submit_format = query or task.get("submit_format", "source")
            source = task["source"]
            if submit_format == "kproof" and not task.get("certificates_enabled", True):
                source = None
            return {**task, "submit_format": submit_format, "source": source}
        if endpoint.endswith("/certificate?download=1"):
            assert task.get("certificates_enabled", True)
            artifact = default_artifact + task.get("certificate_revision", "").encode()
            return dict(status="READY", merge_version=task["merge_version"], lean=task["source"],
                        module=task["module_name"], statement=task["frozen_statement"],
                        kproof=base64.b64encode(artifact).decode(),
                        kproof_sha256=gw.digest(artifact), source_sha256=gw.digest(task["source"].encode()))
        if endpoint.endswith("/credits"):
            return dict(primary_model="model", primary_harness="other")
        assert endpoint == gw.API + "/report"
        reports.append(gateway_report(payload)["jobs"][0])

    def official(repo, argv, env, *, certificate=None):
        lease = repo / ".git/goldbach-lease.json"
        if argv[0] == "claim":
            claims.append((repo, env["login"]))
            if remote["state"] == "busy":
                raise gw.DeskBusy("handle_already_active")
            assert not lease.exists()
            git(repo, "switch", "-qc", "proof")
            gw.save(lease, dict(handle=env["login"], branch="proof", gap=GAP))
            remote.update(handle=env["login"], state="working")
        elif argv == ["status", "--json"]:
            assert env["login"] == gw.read(lease)["handle"]
            return json.dumps(remote)
        elif argv == ["submit", "--help"]:
            return "--harness {other}"
        else:
            assert argv[0] == "submit"
            head = git(repo, "rev-parse", "HEAD")
            previous = gw.read(lease).get("requested", {})
            if previous.get("uploaded") and previous["head"] == head:
                return  # The official CLI short-circuits an already uploaded commit.
            proof = (repo / GAP["file"]).read_text()
            uploads.append(proof)
            formats.append("kproof" if certificate else "source")
            if proof == "B":
                raise gw.GatewayError("interrupted before registration")
            receipt_id = proof + "-kproof" if certificate else proof
            if certificate and certificate[0].read_bytes() != default_artifact:
                receipt_id += "-" + certificate[2][:8]
            receipt = dict(submission_id=receipt_id, head=head, uploaded=True)
            gw.save(lease, {**gw.read(lease), "requested": receipt})
            remote.update(state="submitted", submission_id=receipt_id)

    monkeypatch.setattr(gw, "request_json", host)
    monkeypatch.setattr(gw, "account_env", lambda repo, account: {"login": account})
    monkeypatch.setattr(gw, "official", official)

    def cycle():
        gateway = gw.Gateway(args)  # Load only what survived the previous cycle.
        gateway.cycle()
        return gateway.jobs[ident]

    return SimpleNamespace(task=task, remote=remote, claims=claims, uploads=uploads, reports=reports, formats=formats, cycle=cycle)


def test_expired_early_claim_restarts_in_a_clean_checkout(desk, monkeypatch):
    now = gw.time.time()
    monkeypatch.setattr(gw.time, "time", lambda: now)
    assert desk.cycle()["state"] == "claimed"
    desk.remote["state"] = "expired"
    now += 301
    assert desk.cycle()["state"] == "expired"
    assert not desk.claims[0][0].exists()
    desk.task.update(account="Second", mode="before_submit")
    assert desk.cycle()["state"] == "expired"
    desk.task.update(source="A", merge_version=1)
    assert desk.cycle()["state"] == "submitted"
    (old_repo, first), (new_repo, second) = desk.claims
    assert old_repo != new_repo and (first, second) == ("First", "Second")
    desk.remote["state"] = "accepted"
    assert desk.cycle()["state"] == "accepted"
    assert desk.uploads == ["A"]


@pytest.mark.parametrize("binding", [None, "goldbach-lease.json", "goldbach-claim-pending.json"])
def test_account_switch_after_quota_refusal(desk, monkeypatch, binding):
    official = gw.official

    def claim_with_binding(repo, argv, env, **kwargs):
        try:
            return official(repo, argv, env, **kwargs)
        except gw.DeskBusy:
            if binding:
                gw.save(repo / ".git" / binding, {"handle": "First"})
            raise

    monkeypatch.setattr(gw, "official", claim_with_binding)
    desk.remote["state"] = "busy"
    job = desk.cycle()
    assert job["state"] == "claiming" and job["retry_after"] > gw.time.time()
    repo, _ = desk.claims[0]
    assert repo.exists() == bool(binding)
    desk.task["account"] = "Second"
    desk.remote["state"] = "working"
    job = desk.cycle()
    if binding:
        assert job["account"] == "First" and len(desk.claims) == 1
    else:
        assert job["state"] == "claimed" and desk.claims == [(repo, "First"), (repo, "Second")]
        assert job["retry_after"] == 0


@pytest.mark.parametrize("lease_state", ["working", "expired"])
def test_restart_after_official_claim_is_saved_and_account_changes(desk, monkeypatch, lease_state):
    now = gw.time.time()
    monkeypatch.setattr(gw.time, "time", lambda: now)
    record_job = gw.Gateway.record

    def interrupt_before_claimed(gateway, ident, **fields):
        if fields.get("state") == "claimed":
            raise SystemExit("simulated process exit")
        record_job(gateway, ident, **fields)

    with monkeypatch.context() as patch:
        patch.setattr(gw.Gateway, "record", interrupt_before_claimed)
        with pytest.raises(SystemExit, match="simulated process exit"):
            desk.cycle()
    old_repo, original_account = desk.claims[0]
    assert gw.read(old_repo.parent / "jobs.json")[GAP["id"]]["state"] == "claiming"
    assert (old_repo / ".git/goldbach-lease.json").is_file()
    desk.task.update(account="Second", source="A", merge_version=1)
    desk.remote["state"] = lease_state
    if lease_state == "working":
        job = desk.cycle()
        assert (job["state"], job["account"]) == ("claimed", original_account)
        now += 301
        desk.remote["state"] = "expired"
    assert desk.cycle()["state"] == "expired"
    assert len(desk.claims) == 1 and not desk.uploads
    assert desk.cycle()["state"] == "submitted"
    assert len(desk.claims) == 2 and desk.claims[1][0] != old_repo
    assert desk.claims[1][1] == "Second" and desk.uploads == ["A"]


@pytest.mark.parametrize("registered", [False, True])
def test_new_verified_revision_after_interrupted_resubmission(desk, registered):
    desk.task.update(source="A", merge_version=1)
    assert desk.cycle()["state"] == "submitted"
    desk.remote.update(state="rejected")
    assert desk.cycle()["state"] == "rejected"
    desk.task.update(source="B", merge_version=2)
    job = desk.cycle()
    assert job["state"] == "submitting" and job["previous_id"] == "A"
    desk.task.update(source="C", merge_version=3)
    if registered:
        repo, _ = desk.claims[0]
        lease = repo / ".git/goldbach-lease.json"
        gw.save(lease, {**gw.read(lease), "requested": dict(head=job["head"], submission_id="B", uploaded=False)})
        assert desk.cycle()["state"] == "submitting"  # Desk status still shows A.
        desk.remote.update(state="submitted", submission_id="B")
        for _ in range(4):
            assert desk.cycle()["state"] == "submitting"
        assert desk.uploads == ["A", "B"]
        desk.remote.update(state="rejected")
        assert desk.cycle()["state"] == "rejected"
    assert desk.cycle()["state"] == "submitted"
    desk.remote.update(state="accepted")
    job = desk.cycle()
    assert (job["state"], job["version"], job["submission_id"]) == ("accepted", 3, "C")
    assert desk.uploads == ["A", "B", "C"]


@pytest.mark.parametrize("registration", ["none", "local_receipt", "remote_receipt", "remote_working_id", "uploaded"])
def test_kproof_recovery_when_certificate_queue_is_disabled(desk, monkeypatch, registration):
    official = gw.official
    calls = []

    def interrupted(repo, argv, env, *, certificate=None):
        if argv == ["status", "--json"]:
            calls.append("status")
        if argv[0] != "submit" or argv == ["submit", "--help"]:
            return official(repo, argv, env)
        calls.append("kproof" if certificate else "source")
        if not certificate:
            assert "--no-kproof" in argv
            return official(repo, argv, env)
        if registration == "uploaded":
            official(repo, argv, env, certificate=certificate)
        elif registration == "local_receipt":
            lease = repo / ".git/goldbach-lease.json"
            receipt = dict(head=git(repo, "rev-parse", "HEAD"), submission_id="A-kproof", uploaded=False)
            gw.save(lease, {**gw.read(lease), "requested": receipt})
        elif registration in {"remote_receipt", "remote_working_id"}:
            desk.remote.update(submission_id="A-kproof",
                               state="submitted" if registration == "remote_receipt" else "working")
        raise gw.GatewayError("simulated interruption")

    monkeypatch.setattr(gw, "official", interrupted)
    desk.task.update(source="A", merge_version=1, submit_format="kproof")
    initial = desk.cycle()
    assert initial["state"] == "submitting" and calls == ["kproof"]
    desk.task.update(submit_format="source", certificates_enabled=False)

    # A response for a different account cannot authorize retrying the upload.
    desk.remote["handle"] = "Other"
    assert desk.cycle()["state"] == "submitting"
    assert calls == ["kproof", "status"]
    desk.remote["handle"] = "First"

    if registration == "none":
        desk.task["source"] = None
        assert desk.cycle()["state"] == "submitting"
        assert calls == ["kproof", "status", "status"]
        desk.task["source"] = "A"
        job = desk.cycle()
        assert (job["state"], job["submit_format"], job["head"]) == ("submitted", "source", initial["head"])
        assert calls == ["kproof", "status", "status", "status", "source"]
        assert desk.cycle()["state"] == "submitted"
        assert desk.uploads == ["A"] and desk.formats == ["source"]
        desk.remote.update(state="accepted")
    else:
        waiting = "submitted" if registration == "uploaded" else "submitting"
        for _ in range(2):
            assert desk.cycle()["state"] == waiting
        assert calls == ["kproof", "status", "status", "status"]
        assert desk.formats == (["kproof"] if registration == "uploaded" else [])
        desk.remote.update(state="accepted", submission_id="A-kproof")
    assert desk.cycle()["state"] == "accepted"
    assert desk.cycle()["state"] == "accepted"
    assert len(desk.claims) == 1
    assert calls.count("source") == int(registration == "none")


def test_format_recovery_does_not_resubmit_an_identical_rejected_source(desk, monkeypatch):
    official = gw.official
    desk.task.update(source="A", merge_version=1)
    first = desk.cycle()
    desk.remote.update(state="rejected")
    assert desk.cycle()["state"] == "rejected"

    def interrupt_before_registration(repo, argv, env, *, certificate=None):
        if certificate:
            raise gw.GatewayError("simulated interruption before registration")
        return official(repo, argv, env)

    monkeypatch.setattr(gw, "official", interrupt_before_registration)
    desk.task.update(submit_format="kproof")
    pending = desk.cycle()
    assert pending["state"] == "submitting" and pending["previous_id"] == first["submission_id"]
    desk.task.update(submit_format="source", certificates_enabled=False)
    recovered = desk.cycle()
    assert (recovered["state"], recovered["submission_id"], recovered["submit_format"]) == ("rejected", "A", "source")
    desk.cycle()
    assert desk.uploads == ["A"] and len(desk.claims) == 1


def test_status_timeouts_after_upload_keep_polling(desk, monkeypatch):
    desk.task.update(source="A", merge_version=1)
    record_job = gw.Gateway.record

    def interrupt(gateway, ident, **fields):
        if fields.get("state") == "submitted":
            raise SystemExit
        record_job(gateway, ident, **fields)

    with monkeypatch.context() as patch:
        patch.setattr(gw.Gateway, "record", interrupt)
        with pytest.raises(SystemExit):
            desk.cycle()

    def timeout(repo, argv, env):
        assert argv == ["status", "--json"]
        raise gw.GatewayError("official status failed")

    with monkeypatch.context() as patch:
        patch.setattr(gw, "official", timeout)
        for _ in range(4):
            job = desk.cycle()
            assert job["state"] == "submitting" and job["failures"] == 0
    desk.remote.update(state="accepted")
    assert desk.cycle()["state"] == "accepted"
    assert desk.uploads == ["A"]


@pytest.mark.parametrize("interrupted", [False, True])
def test_rejected_receipt_keeps_its_version_when_a_revision_is_skipped(desk, interrupted):
    desk.task.update(source="A", merge_version=1)
    desk.cycle()
    desk.remote.update(state="rejected")
    assert desk.cycle()["state"] == "rejected"
    if interrupted:
        desk.task.update(source="B", merge_version=2)
        assert desk.cycle()["state"] == "submitting"
        assert desk.reports[-1]["submission_id"] == ""
    desk.task.update(source="A", merge_version=3)
    skipped = desk.cycle()
    assert skipped["skipped_version"] == 3
    assert (desk.reports[-1]["version"], desk.reports[-1]["submission_id"]) == (1, "A")
    assert "3" in desk.reports[-1]["diagnostic"]
    assert desk.cycle()["updated"] == skipped["updated"]
    desk.task.update(source="C", merge_version=4)
    assert desk.cycle()["state"] == "submitted"
    assert (desk.reports[-1]["version"], desk.reports[-1]["submission_id"]) == (4, "C")
    assert desk.reports[-1]["diagnostic"] == ""


@pytest.mark.parametrize(("revision", "interrupted"), [(1, False), (2, False), (3, True)])
def test_rejected_source_does_not_deduplicate_kproof(desk, revision, interrupted):
    desk.task.update(source="A", merge_version=1)
    first = desk.cycle()
    desk.remote.update(state="rejected")
    rejected = desk.cycle()
    assert rejected["state"] == "rejected"
    journal = desk.claims[0][0].parent / "jobs.json"
    rejected.pop("submit_format")  # Existing installations only submitted source.
    gw.save(journal, {GAP["id"]: rejected})
    if interrupted:
        desk.task.update(source="B", merge_version=2)
        assert desk.cycle()["state"] == "submitting"
    desk.task.update(source="A", merge_version=revision, submit_format="kproof")
    retried = desk.cycle()
    assert retried["state"] == "submitted" and retried["head"] != first["head"]
    assert retried["submission_id"] == "A-kproof"
    assert desk.formats == (["source", "source", "kproof"] if interrupted else ["source", "kproof"])
    desk.remote.update(state="rejected")
    assert desk.cycle()["state"] == "rejected"
    desk.task["merge_version"] += 1
    assert desk.cycle()["skipped_version"] == revision + 1
    assert desk.uploads.count("A") == 2


@pytest.mark.parametrize("history", ["rejected", "interrupted", "legacy_skip"])
def test_rejected_kproof_deduplicates_only_matching_source_and_certificate(desk, history):
    desk.task.update(source="A", merge_version=1, submit_format="kproof")
    first = desk.cycle()
    desk.remote.update(state="rejected")
    rejected = desk.cycle()
    assert rejected["state"] == "rejected" and rejected["kproof_sha256"]
    version = 2
    if history == "legacy_skip":
        # Earlier gateways skipped the new certificate without knowing the rejected digest.
        rejected.pop("kproof_sha256")
        rejected["skipped_version"] = version
        journal = desk.claims[0][0].parent / "jobs.json"
        gw.save(journal, {GAP["id"]: rejected})
    else:
        if history == "interrupted":
            desk.task.update(source="B", merge_version=version, certificate_revision="interrupted")
            assert desk.cycle()["state"] == "submitting"
            version += 1
        desk.task.update(source="A", merge_version=version, certificate_revision="")
        skipped = desk.cycle()
        assert skipped["skipped_version"] == version
        assert (skipped["head"], skipped["kproof_sha256"]) == (first["head"], first["kproof_sha256"])
        assert desk.cycle()["updated"] == skipped["updated"]
        version += 1

    desk.task.update(merge_version=version, certificate_revision="replacement")
    replacement = desk.cycle()
    assert replacement["state"] == "submitted" and replacement["version"] == version
    for field in ("head", "submission_id", "kproof_sha256"):
        assert replacement[field] != first[field]
    repo = desk.claims[0][0]
    assert git(repo, "diff", first["head"], replacement["head"], "--", GAP["file"]) == ""
    desk.remote.update(state="rejected")
    assert desk.cycle()["state"] == "rejected"
    desk.task["merge_version"] += 1
    assert desk.cycle()["skipped_version"] == version + 1
    assert desk.uploads == (["A", "B", "A"] if history == "interrupted" else ["A", "A"])


def test_repeated_upload_failures_still_block_the_pending_version(desk):
    desk.task.update(source="A", merge_version=1)
    desk.cycle()
    desk.remote.update(state="rejected")
    desk.cycle()
    desk.task.update(source="B", merge_version=2)
    for attempt in range(1, 4):
        job = desk.cycle()
        assert job["failures"] == attempt
    assert job["state"] == "blocked" and desk.uploads == ["A", "B", "B", "B"]
    assert (desk.reports[-1]["version"], desk.reports[-1]["submission_id"]) == (2, "")


def test_legacy_skipped_receipt_does_not_guess_an_unknown_version(desk):
    desk.task.update(source="A", merge_version=1)
    desk.cycle()
    desk.remote.update(state="rejected")
    job = desk.cycle()
    journal = desk.claims[0][0].parent / "jobs.json"
    job.pop("skipped_version")
    job.update(version=5, diagnostic="证明与主站已拒绝的提交相同")
    gw.save(journal, {GAP["id"]: job})
    desk.task.update(merge_version=5)
    restored = desk.cycle()
    assert restored["skipped_version"] == 5
    assert (desk.reports[-1]["version"], desk.reports[-1]["submission_id"]) == (0, "A")
    assert desk.uploads == ["A"]


@pytest.mark.parametrize(("paused_at", "reason"), [
    (None, "answer_review"), ("before_review", "answer_review"), ("during_review", "answer_review"),
    ("import_in_review", "answer_review"), ("import_in_review", "claims_closed"),
])
def test_catalogue_reopens_dispatch_without_overriding_local_policy(tmp_path, monkeypatch, official_repo, paused_at, reason):
    keys, tokens = roster(lead="admin", planner="planner")
    ident = GAP["id"]
    policy = "/api/tasks/" + ident + "/policy"
    state = tmp_path / "gateway"
    state.mkdir()

    def official(repo, argv):
        assert argv == ["catalogue-status", "--problem", "goldbach"]
        published = json.loads((repo / "research/gaps.json").read_text())["gaps"][0]
        return json.dumps({"catalogue_revision": git(repo, "rev-parse", "HEAD"),
                           "gaps": [dict(id=ident, proved=False, generated=True, statement_sha256="same-statement",
                                         claims_closed=published.get("claims_closed", False))]})

    monkeypatch.setattr(gw, "official", official)

    def review(enabled):
        gap = {**GAP, reason: True} if enabled else GAP
        (official_repo / "research/gaps.json").write_text(json.dumps({"gaps": [gap]}))
        git(official_repo, "commit", "-qam", "Change review status")

    with mock_service(tmp_path / "host.db") as svc, team_server(svc, tokens) as base:
        args = SimpleNamespace(url=base, token=keys["lead"], state=state, repo=official_repo)
        if paused_at == "import_in_review":
            svc.create_task(**gw.contract(GAP))
            review(True)
        assert gw.sync(args) == 0

        def visible():
            return bool(svc.get_dispatch_queue(model_id="gpt-5.4")["queue"])

        assert visible() == (paused_at != "import_in_review")
        if paused_at == "before_review":
            assert request(base, policy, dict(dispatch_enabled=False), keys["lead"])[0] == 200
        if paused_at != "import_in_review":
            review(True)
        assert gw.sync(args) == 0
        assert not svc.claim_next_node("worker", model_id="gpt-5.4")["dispatched"]
        if paused_at == "during_review":
            assert request(base, policy, dict(dispatch_enabled=False), keys["lead"])[0] == 200
        assert request(base, policy, dict(tags=["team"]), keys["lead"])[0] == 200
        assert request(base, gw.API + "/catalogue/" + ident, dict(catalogue_paused=False), keys["planner"])[0] == 403
        assert request(base, policy, dict(catalogue_paused=False), keys["planner"])[0] == 403
        details = svc.get_task_overview(ident)
        assert details["catalogue_paused"] and details["tags"] == ["team"]
        if paused_at == "import_in_review":
            assert request(base, policy, dict(dispatch_enabled=True), keys["lead"])[0] == 200
        assert not visible()
        review(False)
        assert gw.sync(args) == gw.sync(args) == 0
        assert visible() == (paused_at in (None, "import_in_review"))
        assert request(base, policy, dict(dispatch_enabled=True), keys["lead"])[0] == 200
        result = svc.claim_next_node("worker", model_id="gpt-5.4", required_tags=["team"])
        assert result["dispatched"] and result["task_id"] == ident


def test_generated_gap_reopens_after_catalogue_metadata_changes(tmp_path, monkeypatch, official_repo):
    ident = "L-demo-generated"
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": ident}])
    gap = {**GAP, "id": ident, "answer_review": True}
    args = SimpleNamespace(repo=official_repo, state=tmp_path, token=secrets.token_urlsafe())
    fetches = []

    def official(repo, argv):
        assert argv == ["catalogue-status", "--problem", "goldbach"]
        return json.dumps(dict(catalogue_revision=git(repo, "rev-parse", "HEAD"),
                               gaps=[dict(id=ident, proved=False, generated=True, statement_sha256="unchanged")]))

    def fetch(url, timeout):
        fetches.append(url)
        return io.BytesIO(json.dumps(gap).encode())

    monkeypatch.setattr(gw, "official", official)
    mock_catalogue_fetch(monkeypatch, fetch)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as base:
        args.url = base
        svc.create_task(**gw.contract(gap))
        assert gw.sync(args) == 0
        assert not svc.claim_next_node("worker", model_id="gpt-5.4")["dispatched"]
        gap.pop("answer_review")
        git(official_repo, "commit", "--allow-empty", "-qm", "New published catalogue")
        assert gw.sync(args) == gw.sync(args) == 0
        assert len(fetches) == 3
        assert svc.claim_next_node("worker", model_id="gpt-5.4")["task_id"] == ident


def test_existing_only_sync_recovers_generated_gap_and_tracks_claim_status(tmp_path, monkeypatch, official_repo):
    ident = "L-demo-generated"
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": ident}, {"id": GAP["id"]}])
    gap = dict(GAP, id=ident, claims_closed=True)
    existing = dict(id=ident, proved=False, generated=True, statement_sha256="stable")
    manifest = dict(catalogue_revision=git(official_repo, "rev-parse", "HEAD"),
                    gaps=[existing, dict(existing, id=GAP["id"])])
    args = SimpleNamespace(repo=official_repo, state=tmp_path, token=secrets.token_urlsafe(), existing_only=True)
    monkeypatch.setattr(gw, "official", lambda *_: json.dumps(manifest))
    fetches = []

    def fetch(url, timeout):
        fetches.append(url)
        return io.BytesIO(json.dumps(gap).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as base:
        args.url = base
        svc.create_task(**gw.contract(gap))
        root = gw.request_json(args, gw.API + "/catalogue")[ident]["root"]
        assert gw.sync(args) == 0
        entry = gw.read(tmp_path / "catalogue.json")[ident]
        assert entry["inactive"] and entry["root"] == root
        # Migrate a gateway cache written before claims_closed was stored.
        del entry["gap"]["claims_closed"]
        gw.save(tmp_path / "catalogue.json", {ident: entry})
        assert gw.sync(args) == 0
        assert gw.read(tmp_path / "catalogue.json")[ident]["inactive"]
        assert not svc.get_dispatch_queue(model_id="gpt-5.4")["queue"]
        # The compact manifest can omit claim status for the lifetime of a revision.
        for closed in (False, True):
            gap["claims_closed"] = closed
            assert gw.sync(args) == 0
            assert svc.get_task_overview(ident)["catalogue_paused"] is closed
            assert gw.Gateway(args).catalogue[ident]["inactive"] is closed
            assert bool(svc.get_dispatch_queue(model_id="gpt-5.4")["queue"]) is not closed
        detail_fetches = len(fetches)
        for closed in (False, True):
            existing["claims_closed"] = closed
            assert gw.sync(args) == 0
            catalogue = gw.read(tmp_path / "catalogue.json")
            assert set(catalogue) == {ident}
            assert catalogue[ident]["inactive"] is closed
            assert svc.get_task_overview(ident)["catalogue_paused"] is closed
        assert gw.request_json(args, gw.API + "/catalogue").keys() == {ident}
        assert len(fetches) == detail_fetches


@pytest.mark.parametrize("existing_only", [False, True])
def test_depth_filter_applies_to_imports_existing_tasks_and_old_gateway_state(
        tmp_path, monkeypatch, official_repo, existing_only):
    cases = [
        ("original", False, 0), ("first", True, 1), ("second", True, 2),
        ("deep", True, 8), ("unknown", True, None), ("text", True, "3"),
        ("missing-flag", None, 3),
    ]
    details, manifest, eligible, existing = {}, [], set(), set()
    for label, generated, depth in cases:
        for imported in (True, False):
            ident = f"L-demo-{label}-{'existing' if imported else 'new'}"
            gap = dict(GAP, id=ident)
            gap.pop("depth")
            if depth is not None:
                gap["depth"] = depth
            details[ident] = gap
            item = dict(id=ident, proved=False, statement_sha256="stable")
            if generated is not None:
                item["generated"] = generated
            manifest.append(item)
            if imported:
                existing.add(ident)
            if label in ("original", "second", "deep", "missing-flag") and (imported or not existing_only):
                eligible.add(ident)
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": i} for i in details])
    revision = git(official_repo, "rev-parse", "HEAD")
    monkeypatch.setattr(gw, "official", lambda *_: json.dumps(dict(catalogue_revision=revision, gaps=manifest)))

    def fetch(url, timeout):
        return io.BytesIO(json.dumps(details[url.split("lemma=")[1]]).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    args = SimpleNamespace(repo=official_repo, state=tmp_path, token=secrets.token_urlsafe(), existing_only=existing_only)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as base:
        args.url = base
        for ident in existing:
            svc.create_task(**gw.contract(details[ident]))
        before = gw.request_json(args, gw.API + "/catalogue")
        legacy = {ident: dict(inactive=False, root=before[ident]["root"],
                              gap={k: v for k, v in details[ident].items() if k != "depth"}) for ident in existing}
        gw.save(tmp_path / "catalogue.json", legacy)
        assert gw.Gateway(args).catalogue == {}
        assert gw.sync(args) == gw.sync(args) == 0
        assert set(gw.Gateway(args).catalogue) == eligible
        after = gw.request_json(args, gw.API + "/catalogue")
        assert set(after) == existing | eligible
        for ident in existing:
            assert after[ident]["root"] == before[ident]["root"]
            assert after[ident]["catalogue_paused"] == (ident not in eligible)
            if ident not in eligible:
                with pytest.raises(ValueError, match="catalogue-paused"):
                    svc.claim_node(after[ident]["root"], "worker", model_id="gpt-5.4")
                task = gw.request_json(args, gw.API + "/" + ident)
                task.update(backend="lean", account="Team", mode="before_submit", source="ready")
                assert not gw.Gateway.eligible(task, legacy[ident], "Team")
        assert {row["task_id"] for row in svc.get_dispatch_queue(model_id="gpt-5.4")["queue"]} == eligible
        item = next(item for item in manifest if item["id"] == "L-demo-second-existing")
        for depth in (1, 2):
            item["depth"] = depth
            assert gw.sync(args) == 0
            assert (item["id"] in gw.Gateway(args).catalogue) == (depth == 2)
            assert svc.get_task_overview(item["id"])["catalogue_paused"] == (depth == 1)


@pytest.mark.parametrize("generated,depth,detail_error", [
    (False, 0, False), (True, 1, False), (True, 2, True),
])
def test_existing_only_preserves_unverified_host_task(
        tmp_path, monkeypatch, official_repo, capsys, generated, depth, detail_error):
    ident = "L-demo-collision"
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": ident}])
    gap = dict(GAP, id=ident, depth=depth)
    item = dict(id=ident, generated=generated, statement_sha256="stable", proved=False)
    manifest = dict(catalogue_revision=git(official_repo, "rev-parse", "HEAD"), gaps=[item])
    monkeypatch.setattr(gw, "official", lambda *_: json.dumps(manifest))

    def fetch(url, timeout):
        if detail_error:
            raise gw.HTTPError(url, 404, "not found", {}, None)
        return io.BytesIO(json.dumps(gap).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    args = SimpleNamespace(repo=official_repo, state=tmp_path, token=secrets.token_urlsafe(), existing_only=True)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as base:
        args.url = base
        svc.create_task(**gw.contract(dict(gap, statement="False")))
        assert gw.sync(args) == 1
        error = capsys.readouterr().err
        assert ident in error
        assert ("HTTP 404" if detail_error else "frozen task differs") in error
        assert not svc.get_task_overview(ident)["catalogue_paused"]
        assert gw.Gateway(args).catalogue == {}
        assert svc.claim_next_node("worker", model_id="gpt-5.4")["task_id"] == ident


def test_detail_outage_does_not_block_other_reopened_gaps(tmp_path, monkeypatch, official_repo):
    first, second = "L-demo-reopening", "L-demo-outage"
    manifest = dict(catalogue_revision=git(official_repo, "rev-parse", "HEAD"), gaps=[
        dict(id=key, generated=True, statement_sha256="unchanged", proved=False) for key in (first, second)])
    monkeypatch.setattr(gw, "official", lambda *_: json.dumps(manifest))
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: [{"id": first}, {"id": second}])
    closed, unavailable = True, False

    def fetch(url, timeout):
        key = url.split("lemma=")[1]
        if unavailable and key == second:
            raise gw.HTTPError(url, 503, "unavailable", {}, None)
        return io.BytesIO(json.dumps(dict(GAP, id=key, claims_closed=closed)).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    args = SimpleNamespace(repo=official_repo, state=tmp_path, token=secrets.token_urlsafe())
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        for ident in (first, second):
            svc.create_task(**gw.contract(dict(GAP, id=ident)))
        assert gw.sync(args) == 0
        closed, unavailable = False, True
        assert gw.sync(args) == 1
        catalog = gw.Gateway(args).catalogue
        assert set(catalog) == {first} and not catalog[first]["inactive"]
        assert not svc.get_task_overview(first)["catalogue_paused"]
        assert svc.get_task_overview(second)["catalogue_paused"]
        unavailable = False
        assert gw.sync(args) == 0
        assert not gw.Gateway(args).catalogue[second]["inactive"]


def test_delist_all_preserves_task_policy_and_lease(tmp_path, capsys):
    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        ident = GAP["id"]
        root = "demoRoot"
        svc.create_task(**gw.contract(GAP), root_node_id=root, tags=["team"], priority=23)
        svc.claim_node(root, "member", model_id="gpt-5.4")
        svc.create_task(**gw.contract(dict(GAP, id="L-demo-paused")), dispatch_enabled=False)
        svc.create_task("Conjectures.Demo.Other", "True", task_id="other")
        assert request(base, gw.API + "/catalogue/L-demo-paused", {"catalogue_paused": True}, token)[0] == 200
        args = SimpleNamespace(url=base, token=token)
        assert gw.delist_all(args) == 0
        assert "Paused 1 " in capsys.readouterr().out
        assert gw.delist_all(args) == 0
        assert "Paused 0 " in capsys.readouterr().out
        catalogue = request(base, gw.API + "/catalogue", token=token)[1]
        assert catalogue[ident] == dict(root=root, dispatch_enabled=True, catalogue_paused=True, tags=["team"], priority=23)
        assert not catalogue["L-demo-paused"]["dispatch_enabled"]
        assert not svc.get_task_overview("other")["catalogue_paused"]
        assert svc.renew_lease(root, "member")["lease_expires_at"] > 0


@pytest.mark.skipif(os.name != "posix", reason="gateway CLI uses POSIX file locks")
def test_delist_all_cli_holds_gateway_lock(tmp_path, monkeypatch):
    import fcntl

    def delist(args):
        with (args.state / "gateway.lock").open("a") as probe:
            with pytest.raises(BlockingIOError):
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return 0

    monkeypatch.setenv("PROOFMESH_TOKEN", secrets.token_urlsafe())
    monkeypatch.setattr(gw, "delist_all", delist)
    assert gw.main(["delist-all", "--url", "http://127.0.0.1", "--repo", str(tmp_path / "repo"),
                    "--state", str(tmp_path / "state")]) == 0


@pytest.fixture
def active_desks(official_repo, monkeypatch):
    main, other = "goldbach", "another"
    rows = {main: [], other: []}
    manifests = {main: [], other: []}
    gaps = {main: [], other: []}

    def add(problem, label, points, *, generated=False, depth=0, readiness="ready"):
        ident = "L-demo-" + label
        rows[problem].append(dict(id=ident, points=points, readiness=readiness))
        manifests[problem].append(dict(id=ident, generated=generated, statement_sha256=label,
                                       proved=False, claims_closed=False))
        gaps[problem].append(dict(GAP, id=ident, depth=depth))
        return ident

    def publish():
        (official_repo / "research/gaps.json").write_text(json.dumps({"gaps": gaps[main]}))
        (official_repo / "research/problems.json").write_text(json.dumps({other: {"gaps": gaps[other]}}))
        git(official_repo, "commit", "-qam", "Publish toy desks")
        revision = git(official_repo, "rev-parse", "HEAD")
        monkeypatch.setattr(gw, "official", lambda repo, argv: json.dumps(
            dict(catalogue_revision=revision, gaps=manifests[argv[-1]])))
        monkeypatch.setattr(gw, "fetch_active_tasks", rows.__getitem__)
        monkeypatch.setattr(gw, "public_json", lambda *_: pytest.fail("unnecessary detail request"))

    return SimpleNamespace(rows=rows, manifests=manifests, gaps=gaps, add=add, publish=publish)


def test_scoped_selection_uses_global_rank_and_keeps_discovery_time(tmp_path, monkeypatch, official_repo, active_desks):
    desks = active_desks
    cheap = desks.add("goldbach", "cheap", 2)
    deep = desks.add("goldbach", "cut-eligible", 1, generated=False, depth=2)
    expensive = desks.add("another", "expensive", 501)
    missing = desks.add("another", "unpriced", None)
    later = desks.add("another", "today", 499)
    ready = desks.add("another", "ready", 20)
    waiting = desks.add("goldbach", "blocked", 20, readiness="blocked")
    desks.publish()
    today = desks.rows["another"].pop(2)
    clock = [1000000]
    monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: clock[0]))
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe(),
                           problem=["another", "goldbach"], limit=2, max_points=500, non_cut_only=True)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        assert gw.sync(args) == 0
        catalogue = gw.Gateway(args).catalogue
        assert set(catalogue) == {cheap, ready}
        assert catalogue[ready]["readiness"] == "ready" and catalogue[ready]["points"] == 20
        assert catalogue[ready]["generated"] is False and catalogue[ready]["gap"]["depth"] == 0
        assert catalogue[cheap]["first_seen_at"] == clock[0]

        clock[0] += 86400
        desks.rows["another"].append(today)
        args.limit = 1
        assert gw.sync(args) == 0
        assert set(gw.Gateway(args).catalogue) == {cheap, ready, later}
        args.problem = ["goldbach"]
        assert gw.sync(args) == 0
        catalogue = gw.Gateway(args).catalogue
        assert set(catalogue) == {cheap, ready, later, waiting}
        assert catalogue[waiting]["first_seen_at"] == catalogue[cheap]["first_seen_at"] == clock[0] - 86400
        assert catalogue[later]["first_seen_at"] == clock[0]

        args.delist_existing = True
        svc.create_task(**gw.contract(dict(GAP, id="L-demo-untracked")))
        assert gw.sync(args) == 0
        host = gw.request_json(args, gw.API + "/catalogue")
        assert {i for i, row in host.items() if not row["catalogue_paused"]} == {cheap}
        assert not {expensive, missing, deep} & host.keys()
        assert all(gw.Gateway(args).catalogue[i]["inactive"] for i in (later, waiting, ready))


def test_reconcile_missing_closed_and_removed_contracts(tmp_path, official_repo, active_desks):
    desks = active_desks
    reasons = ("proved", "claims_closed", "resolved", "refutation", "answer_review")
    ids = [desks.add("goldbach", reason.replace("_", "-"), 100) for reason in reasons]
    removed = desks.add("goldbach", "vanished", 90)
    outside = desks.add("another", "outside", 90)
    desks.publish()
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe())
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        assert gw.sync(args) == 0
        desks.rows["goldbach"].pop()
        desks.manifests["goldbach"].pop()
        desks.gaps["goldbach"].pop()
        desks.publish()
        for index, flag in enumerate(reasons):
            source = desks.manifests if index % 2 else desks.rows
            source["goldbach"][index][flag] = True
        desks.rows["another"].clear()
        args.problem = ["goldbach"]
        assert gw.sync(args) == 0
        host = gw.request_json(args, gw.API + "/catalogue")
        assert {i for i in host if host[i]["catalogue_paused"]} == {*ids, removed}
        assert not gw.Gateway(args).catalogue[outside]["inactive"]
        assert {i for i, entry in gw.Gateway(args).catalogue.items() if entry["claims_only_pause"]} == {ids[1]}

        # A detail/contract failure must not fall through to blanket delisting.
        assert request(args.url, gw.API + "/catalogue/" + removed, {"catalogue_paused": False}, args.token)[0] == 200
        cache = gw.read(tmp_path / "catalogue.json")
        cache[removed]["gap"]["statement"] = "False"
        gw.save(tmp_path / "catalogue.json", cache)
        args.delist_existing = True
        assert gw.sync(args) == gw.sync(args) == 1
        assert removed not in gw.Gateway(args).catalogue
        assert not svc.get_task_overview(removed)["catalogue_paused"]


def test_fresh_policy_promotion_and_expiry(tmp_path, monkeypatch, official_repo, active_desks):
    desks = active_desks
    expensive = desks.add("goldbach", "expensive", 1200)
    cheap = desks.add("goldbach", "cheap", 500)
    deferred = desks.add("another", "deferred", 1600)
    desks.publish()
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe(), limit=2)
    clock = [1000000]
    monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: clock[0]))
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        assert gw.sync(args) == 0
        host = gw.request_json(args, gw.API + "/catalogue")
        assert set(host) == {expensive, cheap}
        for ident in host:
            assert host[ident]["priority"] == 60 and host[ident]["tags"] == ["fresh"]
        svc.update_task_policy(cheap, tags=["team"], dispatch_enabled=False)
        svc.update_task_policy(expensive, tags=["team", "fresh"])
        stale_policy = dict(catalogue_paused=False, priority=10, tags=[], expected_tags=["fresh"])
        assert request(args.url, gw.API + "/catalogue/" + expensive, stale_policy, args.token)[0] == 409
        assert svc.get_task_overview(expensive)["tags"] == ["team", "fresh"]
        assert request(args.url, gw.API + "/catalogue/" + cheap, {"catalogue_paused": True}, args.token)[0] == 200
        clock[0] += 48 * 3600 + 1
        args.limit = None
        assert gw.sync(args) == 0
        host = gw.request_json(args, gw.API + "/catalogue")
        assert (host[cheap]["priority"], host[cheap]["tags"]) == (60, ["team", "fresh"])
        assert not host[cheap]["catalogue_paused"] and not host[cheap]["dispatch_enabled"]
        assert (host[expensive]["priority"], host[expensive]["tags"]) == (10, ["team"])
        assert (host[deferred]["priority"], host[deferred]["tags"]) == (10, [])


def test_active_tasks_paginates_and_rejects_incomplete_pages(monkeypatch):
    calls = []
    rows = [{"id": f"L-demo-{index}"} for index in range(101)]

    def fetch(url, timeout):
        calls.append(url)
        offset = int(url.rsplit("=", 1)[1])
        return io.BytesIO(json.dumps(dict(tasks=rows[offset:offset+100], available=101)).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    assert gw.fetch_active_tasks("another") == rows
    assert calls == [gw.SITE + "/problems/another/api/tasks?limit=100&offset=" + str(i) for i in (0, 100, 0, 100)]
    rows.pop()
    with pytest.raises(gw.GatewayError, match="incomplete"):
        gw.fetch_active_tasks("another")


def test_fresh_reopens_task_with_16_manual_tags(tmp_path, active_desks, official_repo, monkeypatch):
    ident = active_desks.add("goldbach", "full", 1500)
    active_desks.publish()
    manual = [f"team-{i}" for i in range(16)]
    now = 1000
    monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now))
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe())
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        svc.create_task(**gw.contract(dict(GAP, id=ident)), tags=manual)
        assert request(args.url, gw.API + "/catalogue/" + ident, {"catalogue_paused": True}, args.token)[0] == 200
        assert gw.sync(args) == 0
        task = svc.get_task_overview(ident)
        assert (task["tags"], task["priority"], task["catalogue_paused"]) == ([*manual, "fresh"], 60, False)
        assert ident in {entry["task_id"] for entry in svc.get_dispatch_queue(model_id="gpt-5.4")["queue"]}

        manual[-1] = "edited"
        svc.update_task_policy(ident, tags=[*manual, "fresh"])
        with pytest.raises(ValueError, match="16"):
            svc.update_task_policy(ident, tags=[*manual, "extra", "fresh"])
        with pytest.raises(ValueError, match="16"):
            svc.update_task_policy(ident, tags=[*manual, "extra"])
        now += 48 * 3600 + 1
        assert gw.sync(args) == 0
        task = svc.get_task_overview(ident)
        assert (task["tags"], task["priority"]) == (manual, 10)


@pytest.mark.parametrize("last", [{}, {"available": 100}, {"available": 102}])
def test_pagination_keeps_first_declared_total(monkeypatch, last):
    pages = iter([dict(tasks=[{"id": f"L-demo-{i}"} for i in range(100)], available=101),
                  dict(tasks=[], **last)])
    monkeypatch.setattr(gw, "public_json", lambda *_: next(pages))
    with pytest.raises(gw.GatewayError, match="inconsistent active task count"):
        gw.fetch_active_tasks("goldbach")


def test_offset_shift_with_constant_count_aborts_before_delisting(tmp_path, monkeypatch):
    rows = [dict(id=f"L-demo-{i}") for i in range(101)]
    active_id = rows[-1]["id"]
    offsets = []

    def page(problem, path):
        offset = int(path.rsplit("=", 1)[1])
        if offsets == [0]:
            rows.pop(0)
            rows.append(dict(id="L-demo-new"))
        offsets.append(offset)
        return dict(tasks=rows[offset:offset + 100], available=101)

    gap = dict(GAP, id=active_id)
    revision = "1" * 40
    monkeypatch.setattr(gw, "public_json", page)
    monkeypatch.setattr(gw, "official", lambda *_: json.dumps(dict(catalogue_revision=revision,
                                                                   gaps=[dict(gap, claims_closed=False)])))
    monkeypatch.setattr(gw, "command", lambda repo, cmd: json.dumps({"gaps": [gap]})
                        if cmd[-1].endswith("gaps.json") else "{}")
    args = SimpleNamespace(state=tmp_path, repo=tmp_path, token=secrets.token_urlsafe(), existing_only=True)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        svc.create_task(**gw.contract(gap))
        with pytest.raises(gw.GatewayError, match="active task IDs changed"):
            gw.sync(args)
        assert offsets == [0, 100, 0, 100]
        assert not svc.get_task_overview(active_id)["catalogue_paused"]
        assert not (tmp_path / "catalogue.json").exists()


@pytest.mark.parametrize("bulk", [False, True])
def test_conflict_survives_later_host_503(tmp_path, active_desks, official_repo, monkeypatch, bulk):
    ids = [active_desks.add("goldbach", label, 100) for label in ("one", "two")]
    active_desks.publish()
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe(),
                           problem=["goldbach"], delist_existing=True)
    snapshots = []
    request_json = gw.request_json

    def interrupt(args, path, data=None):
        ident = path.rsplit("/", 1)[-1]
        if ident in ids and data is None:
            snapshots.append(ident)
            if len(snapshots) == 2:
                raise gw.HTTPError(path, 503, "Host unavailable", {}, None)
            return dict(request_json(args, path), frozen_statement="False")
        return request_json(args, path, data)

    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        for ident in ids:
            svc.create_task(**gw.contract(dict(GAP, id=ident)))
        if bulk:
            assert gw.sync(args) == 0
            args.problem = ["another"]
        monkeypatch.setattr(gw, "request_json", interrupt)
        with pytest.raises(gw.HTTPError) as failure:
            gw.sync(args)
        assert failure.value.code == 503
        conflict = snapshots[0]
        assert gw.read(tmp_path / "catalogue.json")[conflict]["refresh_failed"]
        monkeypatch.setattr(gw, "request_json", request_json)
        args.problem = ["another"]
        assert gw.sync(args) == 1
        assert not svc.get_task_overview(conflict)["catalogue_paused"]
        assert svc.get_task_overview(snapshots[1])["catalogue_paused"]


def test_first_contract_conflict_survives_scoped_delist(tmp_path, active_desks, official_repo):
    desks = active_desks
    ident = desks.add("goldbach", "collision", 100)
    desks.publish()
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe(),
                           problem=["goldbach"], delist_existing=True)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        svc.create_task(**gw.contract(dict(GAP, id=ident, statement="False")))
        assert gw.sync(args) == 1
        assert gw.read(tmp_path / "catalogue.json")[ident]["refresh_failed"]
        assert gw.read(tmp_path / "catalogue.json")[ident]["problem"] == "goldbach"
        args.problem = ["another"]
        assert gw.sync(args) == 1
        assert not svc.get_task_overview(ident)["catalogue_paused"]
        assert ident not in gw.Gateway(args).catalogue

        # Disappearance alone cannot clear the marker or supply a frozen contract.
        desks.rows["goldbach"].clear()
        desks.manifests["goldbach"].clear()
        desks.gaps["goldbach"].clear()
        desks.publish()
        args.problem = ["goldbach"]
        assert gw.sync(args) == 1
        assert not svc.get_task_overview(ident)["catalogue_paused"]

        desks.add("goldbach", "collision", 100)
        desks.gaps["goldbach"][0]["statement"] = "False"
        desks.publish()
        assert gw.sync(args) == 0
        assert ident in gw.Gateway(args).catalogue
        args.problem = ["another"]
        assert gw.sync(args) == 0
        assert svc.get_task_overview(ident)["catalogue_paused"]


def test_manual_task_checks_live_claims_on_each_sync(tmp_path, monkeypatch, active_desks, official_repo):
    desks = active_desks
    ident = desks.add("goldbach", "manual", 100)
    del desks.manifests["goldbach"][0]["claims_closed"]
    desks.publish()
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe())
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        svc.create_task(**gw.contract(dict(GAP, id=ident)))
        for closed in (True, False):
            detail = dict(desks.gaps["goldbach"][0], claims_closed=closed)
            monkeypatch.setattr(gw, "public_json", lambda *_: detail.copy())
            assert gw.sync(args) == 0
            assert svc.get_task_overview(ident)["catalogue_paused"] is closed
            assert gw.Gateway(args).catalogue[ident]["inactive"] is closed


def test_catalogue_tag_cas_checks_second_connection_commit(tmp_path, monkeypatch):
    path = tmp_path / "host.db"
    token = secrets.token_urlsafe()
    ident = GAP["id"]
    with mock_service(path) as svc, mock_service(path) as planner, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(GAP), tags=["old"], priority=23)
        update = svc.update_task_policy

        def commit_before_gateway_write(task_id, **data):
            planner.update_task_policy(task_id, tags=["team"])
            return update(task_id, **data)

        monkeypatch.setattr(svc, "update_task_policy", commit_before_gateway_write)
        policy = dict(catalogue_paused=True, tags=["old", "fresh"], expected_tags=["old"], priority=60)
        status, _ = request(base, gw.API + "/catalogue/" + ident, policy, token)
        assert status == 409
        task = planner.get_task_overview(ident)
        assert (task["tags"], task["priority"], task["catalogue_paused"]) == (["team"], 23, False)


@pytest.mark.parametrize("succeed", (True, False))
def test_detail_retries_429_at_most_three_times(tmp_path, monkeypatch, succeed):
    calls, sleeps = [], []
    headers = [{"Retry-After": "6"}, {"Retry-After": "Thu, 01 Jan 1970 00:00:10 GMT"}, {}, {}]

    def fetch(url, timeout):
        index = len(calls)
        calls.append(url)
        if index == 3 and succeed:
            return io.BytesIO(json.dumps(GAP).encode())
        raise gw.HTTPError(url, 429, "busy", headers[index], None)

    monkeypatch.setattr(gw, "time", SimpleNamespace(sleep=sleeps.append, time=lambda: 2))
    mock_catalogue_fetch(monkeypatch, fetch)
    item = dict(id=GAP["id"], generated=True, statement_sha256="fixture")
    if succeed:
        assert gw.catalogue_gap("goldbach", item, None, "revision", tmp_path) == GAP
    else:
        with pytest.raises(gw.CatalogueDeferred) as caught:
            gw.catalogue_gap("goldbach", item, None, "revision", tmp_path)
        assert caught.value.retry_at == 10
    assert calls == [gw.SITE + "/api/task?lemma=" + GAP["id"]] * 4
    assert sleeps == [6, 8, 4]


@pytest.mark.parametrize("headers,waits,retry_at", [
    (["86400"], [], 86500),
    (["Thu, 01 Jan 1970 00:04:00 GMT"], [], 240),
    (["20", "20"], [20], 140),
    (["1", "1", "1", "90"], [1, 1, 1], 193),
])
def test_retry_after_defers_beyond_lock_wait_budget(monkeypatch, headers, waits, retry_at):
    responses = iter(headers)
    sleeps = []

    def fetch(url, timeout):
        raise gw.HTTPError(url, 429, "busy", {"Retry-After": next(responses)}, None)

    monkeypatch.setattr(gw, "time", SimpleNamespace(sleep=sleeps.append, time=lambda: 100 + sum(sleeps)))
    mock_catalogue_fetch(monkeypatch, fetch)
    with pytest.raises(gw.CatalogueDeferred) as caught:
        gw.public_json("goldbach", "/api/tasks")
    assert caught.value.retry_at == retry_at
    assert sleeps == waits


def test_exhausted_page_retries_persist_even_before_first_import(tmp_path, active_desks, official_repo, monkeypatch):
    public_json = gw.public_json
    active_desks.publish()
    calls = []
    now = 1000

    def fetch(url, timeout):
        calls.append(url)
        raise gw.HTTPError(url, 429, "busy", {"Retry-After": "2"}, None)

    monkeypatch.setattr(gw, "fetch_active_tasks", lambda problem: public_json(problem, "/api/tasks"))
    mock_catalogue_fetch(monkeypatch, fetch)
    monkeypatch.setattr(gw, "time", SimpleNamespace(sleep=lambda _: None, time=lambda: now))
    args = SimpleNamespace(state=tmp_path, repo=official_repo, token=secrets.token_urlsafe())
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=args.token) as args.url:
        for now in (1000, 1001):
            with pytest.raises(gw.CatalogueDeferred) as caught:
                gw.sync(args)
            assert caught.value.retry_at == 1002
            assert gw.read(tmp_path / gw.SYNC_RETRY_FILE) == 1002
            assert len(calls) == 4
        assert not (tmp_path / "catalogue.json").exists()


@pytest.mark.skipif(os.name != "posix", reason="gateway CLI uses POSIX file locks")
def test_deferred_detail_allows_receipt_polls_and_delist(tmp_path, monkeypatch, active_desks, official_repo):
    import fcntl

    desks = active_desks
    first = desks.add("goldbach", "first", 100)
    second = desks.add("goldbach", "second", 200)
    del desks.manifests["goldbach"][1]["claims_closed"]
    public_json = gw.public_json
    desks.publish()
    now = 1000
    fetch_times, poll_times = [], []
    state = tmp_path / "private"
    state.mkdir(mode=0o700)
    gw.save(state / "jobs.json", {first: dict(account="Team", state="submitted", version=1, updated=0,
                                              submission_id="previous", published_sha="")})

    def fetch(url, timeout):
        assert url.endswith("lemma=" + second)
        fetch_times.append(now)
        if len(fetch_times) == 1:
            raise gw.HTTPError(url, 429, "busy", {"Retry-After": "120"}, None)
        return io.BytesIO(json.dumps(dict(GAP, id=second, claims_closed=False)).encode())

    class StopRun(Exception):
        pass

    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        cli = ["--url", base, "--repo", str(official_repo), "--state", str(state)]

        def between_cycles(seconds):
            nonlocal now
            assert seconds == 60
            if now == 1000:
                assert set(gw.read(state / "catalogue.json")) == {first}
                with (state / "gateway.lock").open("a") as probe:
                    fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
                assert gw.main(["delist-all", *cli]) == 0
                assert svc.get_task_overview(first)["catalogue_paused"]
                assert gw.read(state / gw.SYNC_RETRY_FILE) == 1120
                raise StopRun
            if now >= 1120:
                raise StopRun
            now += seconds

        monkeypatch.setenv("PROOFMESH_TOKEN", token)
        # Use the real public_json retry path beneath the synthetic desk fixture.
        monkeypatch.setattr(gw, "public_json", public_json)
        mock_catalogue_fetch(monkeypatch, fetch)
        monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now, sleep=between_cycles))
        monkeypatch.setattr(gw, "account_env", lambda *_: {})
        monkeypatch.setattr(gw.Gateway, "reconcile", lambda *_: poll_times.append(now))
        with pytest.raises(StopRun):
            gw.main(["run", *cli, "--sync-interval", "0"])
        # Restart before the deadline with an existing catalogue and periodic sync disabled.
        now = 1060
        with pytest.raises(StopRun):
            gw.main(["run", *cli, "--sync-interval", "0"])
        assert not (state / gw.SYNC_RETRY_FILE).exists()
        now = 1180
        with pytest.raises(StopRun):
            gw.main(["run", *cli, "--sync-interval", "0"])
        assert fetch_times == [1000, 1120]
        assert poll_times == [1000, 1060, 1120, 1180]
        assert set(gw.read(state / "catalogue.json")) == {first, second}
        assert not svc.get_task_overview(first)["catalogue_paused"]


def test_catalogue_endpoint_opt_in_activity_and_validation(tmp_path):
    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        leased_id = "L-demo-leased"
        idle_id = "L-demo-idle"
        svc.create_task(**gw.contract(dict(GAP, id=leased_id)), root_node_id="rootLeased", priority=25, tags=["team"])
        svc.create_task(**gw.contract(dict(GAP, id=idle_id)), root_node_id="rootIdle", priority=70)
        svc.claim_node("rootLeased", "member", model_id="gpt-5.4")

        status, default_cat = request(base, gw.API + "/catalogue", token=token)
        assert status == 200
        assert default_cat[leased_id] == dict(
            root="rootLeased", dispatch_enabled=True, catalogue_paused=False, tags=["team"], priority=25
        )
        assert "status" not in default_cat[leased_id]
        assert "leased_nodes" not in default_cat[leased_id]

        status, explicit_zero = request(base, gw.API + "/catalogue?include_activity=0", token=token)
        assert status == 200
        assert explicit_zero == default_cat

        status, with_activity = request(base, gw.API + "/catalogue?include_activity=1", token=token)
        assert status == 200
        assert with_activity[leased_id]["status"] == "ACTIVE"
        assert with_activity[leased_id]["leased_nodes"] == 1
        assert with_activity[idle_id]["status"] == "ACTIVE"
        assert with_activity[idle_id]["leased_nodes"] == 0

        for bad_query in ("?include_activity=yes", "?include_activity=", "?extra=1", "?include_activity=1&extra=1"):
            bad_status, _ = request(base, gw.API + "/catalogue" + bad_query, token=token)
            assert bad_status == 400


def test_sync_priority_statuses_pauses_proved_priority_and_leased_without_full_sync(tmp_path, monkeypatch, capsys):
    token = secrets.token_urlsafe()
    high_proved = "L-demo-high-proved"
    leased_low = "L-demo-leased-low"
    low_unleased = "L-demo-low-unleased"
    disabled_high = "L-demo-disabled-high"
    high_active = "L-demo-high-active"
    all_ids = (high_proved, leased_low, low_unleased, disabled_high, high_active)

    monkeypatch.setattr(gw, "official", lambda *a, **kw: pytest.fail("full sync official CLI must not run"))
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda *a, **kw: pytest.fail("full sync pagination must not run"))

    fetched = []
    responses = {
        high_proved: dict(GAP, id=high_proved, status="proved", claims_closed=False),
        leased_low: dict(GAP, id=leased_low, proved=True, claims_closed=False),
        low_unleased: dict(GAP, id=low_unleased, proved=True, claims_closed=False),
        disabled_high: dict(GAP, id=disabled_high, proved=True, claims_closed=False),
        high_active: dict(GAP, id=high_active, proved=False, claims_closed=False),
    }

    def fake_public_json(problem, path):
        assert problem == "erdos"
        ident = path.split("lemma=")[1]
        fetched.append(ident)
        return dict(responses[ident])

    monkeypatch.setattr(gw, "public_json", fake_public_json)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=high_proved)), priority=80)
        svc.create_task(**gw.contract(dict(GAP, id=leased_low)), root_node_id="rootLeasedLow", priority=10)
        svc.claim_node("rootLeasedLow", "member", model_id="gpt-5.4")
        svc.create_task(**gw.contract(dict(GAP, id=low_unleased)), priority=10)
        svc.create_task(**gw.contract(dict(GAP, id=disabled_high)), priority=90, dispatch_enabled=False)
        svc.create_task(**gw.contract(dict(GAP, id=high_active)), priority=70)

        gw.save(tmp_path / "catalogue.json", {
            ident: dict(problem="erdos", root="root", inactive=False, generated=False,
                        gap=dict(GAP, id=ident, depth=0), claims_only_pause=False)
            for ident in all_ids
        })
        args = SimpleNamespace(state=tmp_path, url=base, token=token)
        assert gw.sync_priority_statuses(args) == 0
        assert "Priority-checked 3 tasks, paused 2, resumed 0, skipped 0." in capsys.readouterr().out
        assert fetched == [leased_low, high_proved, high_active]
        assert svc.get_task_overview(high_proved)["catalogue_paused"]
        assert svc.get_task_overview(leased_low)["catalogue_paused"]
        assert not svc.get_task_overview(low_unleased)["catalogue_paused"]
        assert not svc.get_task_overview(disabled_high)["catalogue_paused"]
        assert not svc.get_task_overview(high_active)["catalogue_paused"]

        cat = gw.read(tmp_path / "catalogue.json")
        assert cat[high_proved]["inactive"] and not cat[high_proved]["priority_claims_pause"]
        assert cat[leased_low]["inactive"] and not cat[leased_low]["priority_claims_pause"]
        assert not cat[high_active]["inactive"]

        # Subsequent cycle skips permanently proved tasks and only checks still-active priority tasks.
        fetched.clear()
        assert gw.sync_priority_statuses(args) == 0
        assert fetched == [high_active]


def test_sync_priority_statuses_claims_closed_pause_resume_and_full_sync_clock(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    reopenable = "L-demo-reopenable"
    delisted = "L-demo-delisted"
    claims_closed = True

    def fake_public_json(problem, path):
        ident = path.split("lemma=")[1]
        return dict(GAP, id=ident, claims_closed=claims_closed, proved=False)

    monkeypatch.setattr(gw, "public_json", fake_public_json)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=reopenable)), priority=80)
        svc.create_task(**gw.contract(dict(GAP, id=delisted)), priority=90)
        assert request(base, gw.API + "/catalogue/" + delisted, {"catalogue_paused": True}, token)[0] == 200

        catalog_path = tmp_path / "catalogue.json"
        gw.save(catalog_path, {
            reopenable: dict(problem="goldbach", root="r1", inactive=False, generated=False,
                             gap=dict(GAP, id=reopenable, depth=0), claims_only_pause=False),
            delisted: dict(problem="goldbach", root="r2", inactive=True, generated=False,
                           gap=dict(GAP, id=delisted, depth=0), claims_only_pause=True),
        })
        original_mtime = catalog_path.stat().st_mtime - 7200
        os.utime(catalog_path, (original_mtime, original_mtime))

        args = SimpleNamespace(state=tmp_path, url=base, token=token)
        assert gw.sync_priority_statuses(args) == 0
        assert svc.get_task_overview(reopenable)["catalogue_paused"]
        assert svc.get_task_overview(delisted)["catalogue_paused"]
        assert gw.read(tmp_path / "catalogue.json")[reopenable]["priority_claims_pause"]
        # Original full-sync timestamp was preserved before catalogue.json was rewritten.
        assert abs(gw.read(tmp_path / gw.FULL_SYNC_FILE) - original_mtime) < 1.0

        # When upstream reopens claims, only priority_claims_pause tasks resume; delisted tasks stay paused.
        claims_closed = False
        assert gw.sync_priority_statuses(args) == 0
        assert not svc.get_task_overview(reopenable)["catalogue_paused"]
        assert svc.get_task_overview(delisted)["catalogue_paused"]
        assert not gw.read(tmp_path / "catalogue.json")[reopenable]["priority_claims_pause"]


def test_sync_priority_statuses_respects_limit_and_rotates_lru(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    leased = "L-demo-rot-leased"
    high_a = "L-demo-rot-a"
    high_b = "L-demo-rot-b"
    high_c = "L-demo-rot-c"
    now = 1000
    fetched = []

    monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now, sleep=lambda _: None))
    monkeypatch.setattr(gw, "public_json", lambda problem, path: (
        fetched.append(path.split("lemma=")[1]) or dict(GAP, id=path.split("lemma=")[1], claims_closed=False)
    ))

    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=leased)), root_node_id="rootRotLeased", priority=10)
        svc.claim_node("rootRotLeased", "member", model_id="gpt-5.4")
        svc.create_task(**gw.contract(dict(GAP, id=high_a)), priority=90)
        svc.create_task(**gw.contract(dict(GAP, id=high_b)), priority=80)
        svc.create_task(**gw.contract(dict(GAP, id=high_c)), priority=70)

        gw.save(tmp_path / "catalogue.json", {
            ident: dict(problem="goldbach", root="r", inactive=False, generated=False,
                        gap=dict(GAP, id=ident, depth=0), claims_only_pause=False)
            for ident in (leased, high_a, high_b, high_c)
        })
        args = SimpleNamespace(state=tmp_path, url=base, token=token, priority_sync_limit=2)

        assert gw.sync_priority_statuses(args) == 0
        assert fetched == [leased, high_a]

        fetched.clear()
        now = 1300
        assert gw.sync_priority_statuses(args) == 0
        assert fetched == [leased, high_b]

        fetched.clear()
        now = 1600
        assert gw.sync_priority_statuses(args) == 0
        assert fetched == [leased, high_c]


def test_sync_priority_statuses_handles_429_and_transient_errors(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    first = "L-demo-rate-a"
    second = "L-demo-rate-b"
    bad_contract = "L-demo-rate-c"
    now = 2000
    calls = []

    def fake_public_json(problem, path):
        ident = path.split("lemma=")[1]
        calls.append(ident)
        if ident == first:
            return dict(GAP, id=first, proved=True)
        if ident == second:
            raise gw.CatalogueDeferred(now + 90)
        return dict(GAP, id=bad_contract, statement="theorem different : False := by sorry", claims_closed=True)

    monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now, sleep=lambda _: None))
    monkeypatch.setattr(gw, "public_json", fake_public_json)

    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=first)), priority=90)
        svc.create_task(**gw.contract(dict(GAP, id=second)), priority=80)
        svc.create_task(**gw.contract(dict(GAP, id=bad_contract)), priority=70)

        gw.save(tmp_path / "catalogue.json", {
            ident: dict(problem="goldbach", root="r", inactive=False, generated=False,
                        gap=dict(GAP, id=ident, depth=0), claims_only_pause=False)
            for ident in (first, second, bad_contract)
        })
        args = SimpleNamespace(state=tmp_path, url=base, token=token)

        with pytest.raises(gw.CatalogueDeferred) as caught:
            gw.sync_priority_statuses(args)
        assert caught.value.retry_at == 2090
        assert gw.read(tmp_path / gw.PRIORITY_RETRY_FILE) == 2090
        assert not (tmp_path / gw.SYNC_RETRY_FILE).exists()
        # Work completed before the 429 was persisted.
        assert svc.get_task_overview(first)["catalogue_paused"]
        assert gw.read(tmp_path / "catalogue.json")[first]["inactive"]

        # Subsequent priority sync before deadline defers without hitting upstream.
        calls.clear()
        now = 2050
        with pytest.raises(gw.CatalogueDeferred):
            gw.sync_priority_statuses(args)
        assert calls == []

        # After backoff expires, a contract mismatch is skipped safely without pausing the task.
        now = 2100
        monkeypatch.setattr(gw, "public_json", lambda problem, path: (
            dict(GAP, id=second, claims_closed=False)
            if path.endswith(second)
            else dict(GAP, id=bad_contract, statement="theorem different : False := by sorry", claims_closed=True)
        ))
        assert gw.sync_priority_statuses(args) == 1
        assert not svc.get_task_overview(second)["catalogue_paused"]
        assert not svc.get_task_overview(bad_contract)["catalogue_paused"]


def test_resolve_priority_sync_interval_defaults():
    assert gw.resolve_priority_sync_interval(86400, None) == gw.DEFAULT_PRIORITY_SYNC_INTERVAL
    assert gw.resolve_priority_sync_interval(0, None) == 0
    assert gw.resolve_priority_sync_interval(0, 120) == 120
    assert gw.resolve_priority_sync_interval(86400, 0) == 0


@pytest.mark.skipif(os.name != "posix", reason="gateway CLI uses POSIX file locks")
def test_run_loop_runs_lightweight_priority_sync_between_daily_full_syncs(tmp_path, monkeypatch, active_desks, official_repo):
    desks = active_desks
    target = desks.add("goldbach", "priority-target", 100)
    desks.publish()
    now = 1000
    full_sync_times = []
    priority_checks = []
    proved_upstream = False
    state = tmp_path / "private"
    state.mkdir(mode=0o700)

    real_sync = gw.sync
    real_public_json = gw.public_json

    def wrapped_sync(args):
        full_sync_times.append(now)
        return real_sync(args)

    def fake_public_json(problem, path):
        if path.startswith("/api/task?lemma="):
            priority_checks.append(now)
            return dict(GAP, id=target, status="proved" if proved_upstream else "open", claims_closed=False)
        return real_public_json(problem, path)

    class StopRun(Exception):
        pass

    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        cli = ["--url", base, "--repo", str(official_repo), "--state", str(state)]

        def between_cycles(seconds):
            nonlocal now, proved_upstream
            if now == 1000:
                proved_upstream = True
                now = 1300
                return
            if now == 1300:
                assert svc.get_task_overview(target)["catalogue_paused"]
                raise StopRun
            raise StopRun

        monkeypatch.setenv("PROOFMESH_TOKEN", token)
        monkeypatch.setattr(gw, "sync", wrapped_sync)
        monkeypatch.setattr(gw, "public_json", fake_public_json)
        monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now, sleep=between_cycles))
        monkeypatch.setattr(gw.Gateway, "cycle", lambda self: None)
        with pytest.raises(StopRun):
            gw.main(["run", *cli, "--sync-interval", "86400", "--priority-sync-interval", "300", "--interval", "300"])
        assert full_sync_times == [1000]
        assert priority_checks == [1300]
        assert gw.main(["sync-priority", *cli]) == 0


def test_sync_priority_statuses_never_wakes_task_delisted_by_scoped_sync_or_delist_all(
        tmp_path, monkeypatch, active_desks, official_repo):
    desks = active_desks
    kept = desks.add("goldbach", "kept", 100)
    other = desks.add("another", "other", 100)
    desks.publish()

    claims_closed = {kept: False, other: True}
    fetched = []

    def fake_public_json(problem, path):
        ident = path.split("lemma=")[1]
        fetched.append((problem, ident))
        return dict(GAP, id=ident, claims_closed=claims_closed[ident], proved=False)

    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        sync_args = SimpleNamespace(state=tmp_path, repo=official_repo, url=base, token=token)
        assert gw.sync(sync_args) == 0

        # Step 1: priority sync pauses `other` solely due to temporary claims_closed.
        monkeypatch.setattr(gw, "public_json", fake_public_json)
        priority_args = SimpleNamespace(state=tmp_path, url=base, token=token)
        assert gw.sync_priority_statuses(priority_args) == 0
        assert svc.get_task_overview(other)["catalogue_paused"]
        assert gw.read(tmp_path / "catalogue.json")[other]["priority_claims_pause"]

        # Step 2: scoped full sync with --delist-existing delists `other` (outside --problem goldbach).
        scoped_delist = SimpleNamespace(
            state=tmp_path, repo=official_repo, url=base, token=token,
            problem=["goldbach"], delist_existing=True,
        )
        assert gw.sync(scoped_delist) == 0
        cat = gw.read(tmp_path / "catalogue.json")
        assert cat[other]["inactive"] and not cat[other]["priority_claims_pause"]

        # Step 3: upstream reopens claims on `other`; unscoped priority sync must NOT wake it.
        claims_closed[other] = False
        fetched.clear()
        assert gw.sync_priority_statuses(priority_args) == 0
        assert all(ident != other for _, ident in fetched)
        assert svc.get_task_overview(other)["catalogue_paused"]

        # Chain B: `kept` is paused by priority sync due to claims_closed, then operator runs delist-all.
        claims_closed[kept] = True
        assert gw.sync_priority_statuses(priority_args) == 0
        assert svc.get_task_overview(kept)["catalogue_paused"]
        assert gw.read(tmp_path / "catalogue.json")[kept]["priority_claims_pause"]

        assert gw.delist_all(SimpleNamespace(state=tmp_path, url=base, token=token)) == 0
        cat = gw.read(tmp_path / "catalogue.json")
        assert cat[kept]["inactive"] and not cat[kept]["priority_claims_pause"] and not cat[kept]["claims_only_pause"]

        # Upstream reopens claims on `kept`; priority sync must NOT wake a delist-all task.
        claims_closed[kept] = False
        fetched.clear()
        assert gw.sync_priority_statuses(priority_args) == 0
        assert fetched == []
        assert svc.get_task_overview(kept)["catalogue_paused"]


def test_sync_priority_statuses_short_circuits_on_upstream_5xx_and_network_errors(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    first = "L-demo-sc-first"
    second = "L-demo-sc-second"
    third = "L-demo-sc-third"
    calls = []
    mode = "503"

    def fetch(url, timeout):
        ident = url.split("lemma=")[1]
        calls.append(ident)
        if ident == first:
            return io.BytesIO(json.dumps(dict(GAP, id=first, proved=True)).encode())
        if ident == second:
            if mode == "503":
                raise gw.HTTPError(url, 503, "unavailable", {}, None)
            if mode == "timeout":
                raise TimeoutError("upstream timed out")
            if mode == "404":
                raise gw.HTTPError(url, 404, "not found", {}, None)
        return io.BytesIO(json.dumps(dict(GAP, id=ident, proved=False, claims_closed=False)).encode())

    mock_catalogue_fetch(monkeypatch, fetch)
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=first)), priority=90)
        svc.create_task(**gw.contract(dict(GAP, id=second)), priority=80)
        svc.create_task(**gw.contract(dict(GAP, id=third)), priority=70)

        gw.save(tmp_path / "catalogue.json", {
            ident: dict(problem="goldbach", root="r", inactive=False, generated=False,
                        gap=dict(GAP, id=ident, depth=0), claims_only_pause=False)
            for ident in (first, second, third)
        })
        args = SimpleNamespace(state=tmp_path, url=base, token=token)

        # HTTP 503 aborts the batch immediately after persisting `first`, never requesting `third`.
        with pytest.raises(gw.UpstreamUnavailable):
            gw.sync_priority_statuses(args)
        assert calls == [first, second]
        assert svc.get_task_overview(first)["catalogue_paused"]
        assert gw.read(tmp_path / "catalogue.json")[first]["inactive"]

        # Network timeout also aborts immediately without requesting `third`.
        calls.clear()
        mode = "timeout"
        with pytest.raises(gw.UpstreamUnavailable):
            gw.sync_priority_statuses(args)
        assert calls == [second]

        # Single-task HTTP 404 is skippable and allows `third` to be checked in the same cycle.
        calls.clear()
        mode = "404"
        assert gw.sync_priority_statuses(args) == 1
        assert calls == [second, third]
        assert not svc.get_task_overview(second)["catalogue_paused"]
        assert not svc.get_task_overview(third)["catalogue_paused"]


def test_sync_priority_statuses_ignores_invalid_problem_slug(tmp_path, monkeypatch):
    token = secrets.token_urlsafe()
    bad_slug = "L-demo-bad-slug"
    monkeypatch.setattr(gw, "public_json", lambda *a, **kw: pytest.fail("invalid slug must not be queried"))
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        svc.create_task(**gw.contract(dict(GAP, id=bad_slug)), priority=90)
        gw.save(tmp_path / "catalogue.json", {
            bad_slug: dict(problem="../evil", root="r", inactive=False, generated=False,
                           gap=dict(GAP, id=bad_slug, depth=0), claims_only_pause=False),
        })
        args = SimpleNamespace(state=tmp_path, url=base, token=token)
        assert gw.sync_priority_statuses(args) == 0


@pytest.mark.skipif(os.name != "posix", reason="gateway CLI uses POSIX file locks")
def test_run_loop_defers_priority_sync_when_full_sync_enters_backoff(tmp_path, monkeypatch, official_repo):
    now = 1000
    full_calls = []
    priority_calls = []
    state = tmp_path / "private"
    state.mkdir(mode=0o700)
    gw.save(state / "catalogue.json", {})
    gw.save(state / gw.FULL_SYNC_FILE, 0)

    def failing_sync(args):
        full_calls.append(now)
        raise gw.UpstreamUnavailable("official catalogue unavailable")

    def track_priority(args):
        priority_calls.append(now)
        return 0

    class StopRun(Exception):
        pass

    token = secrets.token_urlsafe()
    with mock_service(tmp_path / "host.db") as svc, team_server(svc, token=token) as base:
        cli = ["--url", base, "--repo", str(official_repo), "--state", str(state)]

        def between_cycles(seconds):
            nonlocal now
            if now == 1000:
                now = 1060
                return
            raise StopRun

        monkeypatch.setenv("PROOFMESH_TOKEN", token)
        monkeypatch.setattr(gw, "sync", failing_sync)
        monkeypatch.setattr(gw, "sync_priority_statuses", track_priority)
        monkeypatch.setattr(gw, "time", SimpleNamespace(time=lambda: now, sleep=between_cycles))
        monkeypatch.setattr(gw.Gateway, "cycle", lambda self: None)
        with pytest.raises(StopRun):
            gw.main(["run", *cli, "--sync-interval", "500", "--priority-sync-interval", "300", "--interval", "60"])
        assert full_calls == [1000]
        assert priority_calls == []


