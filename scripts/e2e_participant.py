"""Run the participant image against real pm-host, PostgreSQL 16 and Lean.

Linux Docker bridge only. Start an isolated database, seed only a signed-in
GitHub session and an open public example, then exercise the normal device, MCP and
queue routes. The legacy server provides device activation and job runners.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from urllib.error import HTTPError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True).strip()


def database(stack):
    container = docker("run", "--rm", "-d", "-p", "127.0.0.1::5432",
                       "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "postgres:16-alpine")
    stack.callback(docker, "stop", "-t", "2", container)
    for _ in range(60):
        if subprocess.run(["docker", "exec", container, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
                          stdout=subprocess.DEVNULL).returncode == 0:
            return "postgresql://postgres@" + docker("port", container, "5432/tcp") + "/postgres"
        time.sleep(1)
    raise RuntimeError("PostgreSQL did not start")


def request(url, path, token=None, body=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    data = json.dumps(body).encode() if body is not None else None
    with urlopen(Request(url + path, data=data, headers=headers), timeout=40) as response:
        return json.load(response)


def exercise(url, token, db, proxy, author):
    from proofmesh import broadcasts

    def rpc(method, **params):
        message = dict(jsonrpc="2.0", id=1, method=method, params=params)
        if proxy is None:
            return request(url, "/mcp", token, message)["result"]
        print(json.dumps(message), file=proxy.stdin, flush=True)
        for line in proxy.stdout:
            reply = json.loads(line)
            if reply.get("id") == 1:
                return reply["result"]
        raise RuntimeError("Client proxy closed")

    def call(tool, **arguments):
        result = rpc("tools/call", name=tool, arguments=arguments)
        assert not result.get("isError"), (tool, result["content"][0]["text"][:200])
        return json.loads(result["content"][0]["text"])

    with db.transaction(write=False) as conn:
        worker = conn.execute("SELECT * FROM verifier_workers WHERE member_id='member'").fetchone()
        assert worker["trusted"] == 0 and worker["backend"] == "lean"
        checks = json.loads(worker["selfcheck_state"])
        assert all(checks[k]["ok"] for k in ("L1", "L1_MATHLIB"))
        assert json.loads(worker["capabilities"])["participant_shared_drafts"] is True
    # If the participant filter regresses, these jobs win over the real draft.
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs
            (job_id,kind,backend,source,created_at,priority,trust_tier,preferred_member_id)
            VALUES ('private','L1','lean','example : True := by trivial',?,999,'DRAFT','outsider'),
                   ('formal','L1','lean','example : True := by trivial',?,999,'AUTHORITATIVE',NULL)""",
                     (time.time(), time.time()))
    print("Host accepted L1 and L1_MATHLIB", flush=True)
    # A reconnecting Agent can acknowledge its first delivery without polling.
    with db.transaction() as conn:
        notice = broadcasts.publish(conn, "host", "maintenance", "Maintenance notice")
    for method in ("initialize", "tools/list"):
        # Broadcast attachment is best-effort under the router's read budget; retry briefly on CI I/O jitter.
        deadline = time.monotonic() + 5
        reply = rpc(method)
        while "proofmesh/broadcasts" not in (reply.get("_meta") or {}) and time.monotonic() < deadline:
            time.sleep(0.1)
            reply = rpc(method)
        meta = reply.get("_meta") or {}
        assert "proofmesh/broadcasts" in meta, (method, sorted(reply))
        feed = meta["proofmesh/broadcasts"]
        assert [row["id"] for row in feed["notices"]] == [notice["id"]]
        assert "request_key" not in feed["notices"][0]
    assert call("acknowledge_global_notice", notice_id=notice["id"]) == {"acknowledged": notice["id"]}
    assert not call("list_global_notices", unread=True)["notices"]
    history = call("list_global_notices", unread=False)
    assert [row["id"] for row in history["notices"]] == [notice["id"]]
    catalog = rpc("tools/list")
    assert "proofmesh/broadcasts" not in catalog.get("_meta", {})
    tools = {tool["name"] for tool in catalog["tools"]}
    assert {"claim_next_node", "verify_draft", "get_verification_job", "save_checkpoint"} <= tools
    print("MCP initialized via", "client.pyz stdio" if proxy else "HTTP", flush=True)
    claim = call("claim_next_node", agent_id=author, model_id="gpt-6.2-sol",
                 harness="codex", task_ids=["even_sum_bound"])
    assert claim.get("node_id") == "demo_root", claim.get("reason")
    common = dict(node_id="demo_root", agent_id=author, lease_epoch=claim["lease_epoch"])
    for proof, expected in [("by exact Nat.le_refl 99", False), ("by decide", True)]:
        sid = secrets.token_hex(12)
        receipt = call("verify_draft", **common, proof_body=proof, submission_id=sid)
        print("Submitted", receipt["status"], flush=True)
        for _ in range(240):
            if receipt.get("status") in ("DONE", "FAILED"):
                break
            time.sleep(1)
            receipt = call("get_verification_job", job_id=receipt["job_id"])
        with db.transaction(write=False) as conn:
            job = conn.execute("SELECT * FROM verification_jobs WHERE submission_id=?", (sid,)).fetchone()
            if not job:
                raise AssertionError(("No verifier job", receipt["status"], (receipt.get("result") or {}).get("errors")))
            print("Worker receipt", job["status"], job["execution_class"], flush=True)
            assert job["preferred_member_id"] == author
            assert job["worker_id"] == worker["worker_id"]
            assert job["backend"] == "lean" and job["trust_tier"] == "DRAFT"
            assert job["worker_member_id"] == "member" and job["requires_mathlib"]
            result = json.loads(job["result_json"])
            assert result["compiler_checked"] and result["ok"] is expected
            if not expected:
                assert job["execution_class"] == "LEAN_DIAG"
            public = receipt["result"]
            print("verify_draft", receipt["status"], public.get("execution_class"), flush=True)
            assert public["ok"] is expected and public["compiler_checked"]
            assert receipt["status"] == job["status"]
            assert public.get("execution_class") == job["execution_class"]
    call("save_checkpoint", **common, release=True, note="Integration test", submission_id=secrets.token_hex(12))
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM nodes WHERE node_id='demo_root'").fetchone()[0] == "OPEN"
        assert conn.execute("""SELECT COUNT(*) FROM verification_jobs WHERE job_id IN ('private','formal')
                            AND status='QUEUED' AND attempts=0""").fetchone()[0] == 2
    print(f"Lease released. Draft by {author} checked by member. Private and formal jobs untouched.", flush=True)


def exercise_registration(origin, db, service):
    from proofmesh.invites import digest

    def session(uid):
        secret = "pm_web_" + secrets.token_urlsafe(32)
        with db.transaction() as conn:
            conn.execute("INSERT INTO github_sessions VALUES(?,?,?,?)", (digest(secret), uid, str(uid), time.time()+900))
        return secret

    def join(token, name, roles, code="", expected=200):
        body = json.dumps(dict(member_id=name, roles=roles, code=code)).encode()
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Cookie"] = "__Host-proofmesh_session=" + token
        try:
            with urlopen(Request(origin + "/api/github/join", body, headers), timeout=15) as response:
                assert response.status == expected
                return json.load(response)["roles"]
        except HTTPError as exc:
            exc.close()
            assert exc.code == expected, (exc.code, expected)

    ordinary = service.create_invite()
    advanced = service.create_invite(role="planner")
    web, other = session(101), session(102)
    join(None, "guest", ["prover"], expected=401)
    for prefix in ("pm_web_", "pm_setup_"):
        join(prefix + secrets.token_urlsafe(32), "guest", ["prover"], expected=401)
    join(web, "basic", ["admin"], expected=403)
    join(web, "basic", ["trusted_verifier"], expected=403)
    join(web, "basic", ["planner"], expected=403)
    join(web, "basic", ["planner"], ordinary["code"], 403)
    # A first-time member gets both low-tier roles without consuming the planner invite.
    initial = join(web, "basic", ["verifier"], advanced["code"])
    assert set(initial) == {"draft_verifier", "prover"}
    join(other, "BASIC", ["planner"], advanced["code"], 409)
    join(web, "changed", ["prover"], expected=409)
    assert set(join(web, "basic", ["prover"])) == {"draft_verifier", "prover"}
    with ThreadPoolExecutor(max_workers=2) as pool:
        grants = list(pool.map(lambda _: join(web, "basic", ["planner"], advanced["code"]), range(2)))
    assert all(set(g) == {"planner", "draft_verifier"} for g in grants)
    join(other, "second", ["planner"], advanced["code"], 403)
    pending, removed = session(103), session(104)
    with db.transaction() as conn:
        conn.execute("INSERT INTO github_requests VALUES(?,?,?,?,?,?,?)",
                     (103, "old", "old", digest(pending), time.time(), secrets.token_hex(16), '["prover"]'))
        conn.execute("INSERT INTO github_members(github_id,login,member_id,roles,joined_at) VALUES(?,?,?,?,?)",
                     (104, "removed", "removed", "[]", time.time()))
        assert conn.execute("SELECT uses_count FROM invite_codes WHERE role='planner'").fetchone()[0] == 1
        assert conn.execute("SELECT uses_count FROM invite_codes WHERE role='prover'").fetchone()[0] == 0
    join(pending, "new", ["prover"], expected=409)
    join(removed, "removed", ["prover"], expected=403)
    for column in ("revoked_at", "expires_at"):
        invalid = service.create_invite(role="planner")
        with db.transaction() as conn:
            conn.execute(f"UPDATE invite_codes SET {column}=? WHERE invite_id=?", (time.time()-10, invalid["invite_id"]))
        join(other, "second", ["planner"], invalid["code"], 403)
    print("Cookie, role, concurrent invitation and account safeguards passed", flush=True)


def run(args, stack):
    sys.path.insert(0, str(args.fallback.resolve()))
    from proofmesh import server
    from proofmesh.invites import digest

    gateway = docker("network", "inspect", "bridge", "--format", "{{(index .IPAM.Config 0).Gateway}}")
    with socket.socket() as sock:
        sock.bind((gateway, 0))
        bind = f"{gateway}:{sock.getsockname()[1]}"
    origin = "http://" + bind
    dsn = database(stack)
    schema = "pm_e2e_" + secrets.token_hex(6)
    opts = server.host_parser().parse_args(["--db", dsn, "--db-schema", schema, "--verifier-backend",
                                           "lean", "--verifier-mode", "remote", "--no-public-dashboard"])
    db = server.ProofMeshDB(dsn, opts.lease_ttl, schema=schema)
    service = server.build_service(opts, db, server.host_parser(), {})
    setup = "pm_setup_" + secrets.token_urlsafe(32)
    with db.transaction() as conn:
        conn.execute("INSERT INTO github_sessions VALUES(?,?,?,?)", (digest(setup), 456, "member", time.time()+900))
        conn.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports)
            VALUES ('even_sum_bound','Conjectures.Demo.EvenSumBound','2 + 2 ≤ 8','["Mathlib.Data.Nat.Prime.Basic"]','lean','["Mathlib.Data.Nat.Prime.Basic"]')""")
        conn.execute("""INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('even_sum_bound','demo_root','OPEN','2 + 2 ≤ 8','["Mathlib.Data.Nat.Prime.Basic"]')""")

    # Supply ephemeral App settings to enable session validation. No OAuth request is sent.
    os.environ.update(PROOFMESH_GITHUB_CLIENT_ID=secrets.token_hex(10),
                      PROOFMESH_GITHUB_CLIENT_SECRET=secrets.token_hex(24))
    server.ProofMeshHTTPServer.max_reconcile_interval = 2
    srv = stack.enter_context(server.ProofMeshHTTPServer(
        ("127.0.0.1", 0), service, secrets.token_urlsafe(32), {}, False, 2, origin="https://localhost"))
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    stack.callback(srv.shutdown)
    env = dict(os.environ, PROOFMESH_DATABASE_URL=dsn, PROOFMESH_RUST_BIND=bind,
               PROOFMESH_RUST_ALLOW_PUBLIC_BIND="1", PROOFMESH_RUST_PG_SCHEMA=schema,
               PROOFMESH_RUST_HOST_TOKEN=secrets.token_urlsafe(32), PROOFMESH_RUST_GITHUB_LOGIN="1",
               PROOFMESH_RUST_GITHUB_ENFORCED="1", PROOFMESH_OPEN_REGISTRATION="1", PROOFMESH_RUST_ROUTES="health,runtime,tasks,mcp,verifiers",
               PROOFMESH_RUST_BACKEND="lean", PROOFMESH_RUST_L1_SANDBOX="remote",
               PROOFMESH_FALLBACK_UPSTREAM=f"http://127.0.0.1:{srv.server_port}",
               RUST_LOG="error,pm_router::routes=warn")
    subprocess.run([args.host, "--migrate"], check=True, env=env)
    host = stack.enter_context(subprocess.Popen([args.host], env=env))
    stack.callback(host.terminate)
    for _ in range(80):
        if host.poll() is not None:
            raise RuntimeError("pm-host exited")
        try:
            request(origin, "/api/runtime")
            break
        except OSError:
            time.sleep(.25)
    assert request(origin, "/api/github/join")["open_registration"] is True
    if not args.client:
        exercise_registration(origin, db, service)
    account = request(origin, "/auth/github/account", setup, {})
    assert not account["member_id"] and not account["roles"]
    compose = ROOT / "deploy/verifier/compose.yml"
    project = "pm-" + secrets.token_hex(8)
    proxy = None
    if args.client:
        home = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        root = home / ".config/proofmesh" / origin.encode().hex() / b"member".hex()
        root.mkdir(parents=True)
        # Match login --publish: import the installer from a temporary archive,
        # then move it before Compose reads its resources and stdio starts.
        candidate = root / ".client-candidate"
        installed = root / "client.pyz"
        shutil.copyfile(args.client, candidate)
        sys.path.insert(0, str(candidate))
        from proofmesh_client import device_login
        joined = device_login.join_team(origin, setup, account, {"prover", "draft_verifier"})
        os.replace(candidate, installed)
    else:
        joined = request(origin, "/api/github/join", setup, dict(member_id="member", roles=["prover", "verifier"]))
    assert joined["member_id"] == "member" and set(joined["roles"]) == {"prover", "draft_verifier"}
    devices = [{"role": role, "name": "test"} for role in ("prover", "draft_verifier")]
    issued = request(origin, "/auth/github/device/activate", setup, dict(devices=devices))
    verifier = issued["draft_verifier"]["token"]
    print("Code-free GitHub registration and device activation passed", flush=True)
    author = "member"
    if args.client:
        token = root / "draft_verifier.token"
        device_login.atomic_write(token, verifier + "\n")
        prover = root / "prover.token"
        device_login.atomic_write(prover, issued["prover"]["token"] + "\n")
        # The setup session has been consumed. Reinstall must authenticate both
        # files against the real Host without contacting GitHub again.
        previous_home = os.environ.get("HOME")
        os.environ["HOME"] = str(home)
        try:
            cached = device_login.device_paths(argparse.Namespace(reauthorize=False), origin, True,
                                               {"prover", "draft_verifier"})
            assert cached == {"prover": prover, "draft_verifier": token}
        finally:
            if previous_home is None:
                os.environ.pop("HOME", None)
            else:
                os.environ["HOME"] = previous_home
        print("Both device credentials revalidated without a second sign-in", flush=True)
        author = "contributor"
        second = "pm_setup_" + secrets.token_urlsafe(32)
        with db.transaction() as conn:
            conn.execute("INSERT INTO github_sessions VALUES(?,?,?,?)",
                         (digest(second), 457, author, time.time()+900))
        request(origin, "/api/github/join", second, dict(member_id=author, roles=["prover"]))
        devices = [{"role": "prover", "name": "second"}]
        peer = request(origin, "/auth/github/device/activate", second, dict(devices=devices))
        prover = home / "contributor.token"
        device_login.atomic_write(prover, peer["prover"]["token"] + "\n")
        proxy = stack.enter_context(subprocess.Popen(
            [sys.executable, "-I", installed, "mcp", "--url", origin + "/mcp", "--token-file", prover],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8"))
        stack.callback(proxy.terminate)
        project = f"pm-{root.parent.name}-{root.name}"
        if len(project) > 63:
            project = "pm-" + uuid.uuid5(uuid.NAMESPACE_URL, project).hex
        compose = root / "compose.yml"
    dc = ["docker", "compose", "-p", project, "-f", str(compose)]
    environment = dict(os.environ, PROOFMESH_URL=origin, PROOFMESH_TOKEN=verifier)
    stack.callback(subprocess.run, dc + ["down", "-t", "2"], env=environment)
    try:
        if args.client:
            device_login.deploy(origin, token, False)
        else:
            subprocess.run(dc + ["up", "-d", "--wait", "--wait-timeout", "360"], env=environment, check=True)
        exercise(origin, issued["prover"]["token"], db, proxy, author)
    except Exception:
        with db.transaction(write=False) as conn:
            for row in conn.execute("SELECT selfcheck_result FROM verifier_workers"):
                checks = json.loads(row["selfcheck_result"] or "{}")
                print({k: (v.get("ok"), v.get("execution_class")) for k, v in checks.items()})
        raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--fallback", type=Path, required=True)
    parser.add_argument("--client", type=Path)
    with ExitStack() as resources:
        run(parser.parse_args(), resources)
