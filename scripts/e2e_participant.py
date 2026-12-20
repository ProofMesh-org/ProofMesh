"""Run the participant image against real pm-host, PostgreSQL 16, independent ProofMesh-Verifier and Lean.

Linux Docker only. Start an isolated database, seed only a signed-in GitHub
session and an open public example, exercise the device, MCP and retired
verifier boundaries against pm-host, then verify real Lean + Mathlib execution
and signed receipts through the independent ProofMesh-Verifier server and
candidate participant image.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import hashlib
import hmac
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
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
        assert conn.execute("SELECT to_regclass('verifier_workers')").fetchone()[0] is None
        assert conn.execute("SELECT to_regclass('verification_jobs')").fetchone()[0] is None
    try:
        request(url, "/api/verifiers/heartbeat", token, {})
    except HTTPError as exc:
        body = json.load(exc)
        exc.close()
        assert exc.code == 404 and body.get("error") == "route_not_taken_over", (exc.code, body)
    else:
        raise AssertionError("retired /api/verifiers/heartbeat unexpectedly succeeded")
    print("Host confirmed migration 0025 dropped built-in verifier tables and routes", flush=True)
    # A reconnecting Agent can acknowledge its first delivery without polling.
    with db.transaction() as conn:
        notice = broadcasts.publish(conn, "host", "maintenance", "Maintenance notice")
    for method in ("initialize", "tools/list"):
        feed = rpc(method)["_meta"]["proofmesh/broadcasts"]
        assert [row["id"] for row in feed["notices"]] == [notice["id"]]
        assert "request_key" not in feed["notices"][0]
    assert call("acknowledge_global_notice", notice_id=notice["id"]) == {"acknowledged": notice["id"]}
    assert not call("list_global_notices", unread=True)["notices"]
    history = call("list_global_notices", unread=False)
    assert [row["id"] for row in history["notices"]] == [notice["id"]]
    catalog = rpc("tools/list")
    assert "proofmesh/broadcasts" not in catalog.get("_meta", {})
    tools = {tool["name"] for tool in catalog["tools"]}
    assert {"claim_node", "submit_proof", "get_verification_job", "save_checkpoint"} <= tools
    print("MCP initialized via", "client.pyz stdio" if proxy else "HTTP", flush=True)
    claim = call("claim_next_node", agent_id=author, model_id="gpt-6.2-sol",
                 harness="codex", task_ids=["even_sum_bound"])
    assert claim.get("node_id") == "demo_root", claim.get("reason")
    common = dict(node_id="demo_root", agent_id=author, lease_epoch=claim["lease_epoch"])
    retired_draft = rpc(
        "tools/call",
        name="verify_draft",
        arguments=dict(**common, proof_body="by decide", submission_id=secrets.token_hex(12)),
    )
    assert retired_draft.get("isError") is True, retired_draft
    assert "retired" in retired_draft["content"][0]["text"], retired_draft
    print("MCP verify_draft failed closed on retired built-in queue", flush=True)
    call("save_checkpoint", **common, release=True, note="Integration test", submission_id=secrets.token_hex(12))
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM nodes WHERE node_id='demo_root'").fetchone()[0] == "OPEN"
    print(f"Lease released for {author}. Built-in verifier tables and routes remain retired.", flush=True)


def exercise_independent_verifier(verifier_server, image, stack):
    version = docker(
        "run", "--rm", "--network=none", "--cap-drop=ALL",
        "--security-opt=no-new-privileges:true", image, "--version",
    )
    assert version, "participant image pm-worker --version returned empty output"
    missing_hb = subprocess.run(
        [
            "docker", "run", "--rm", "--network=none",
            "--cap-drop=ALL", "--security-opt=no-new-privileges:true",
            image, "--healthcheck",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert missing_hb.returncode == 1, (
        "expected pm-worker --healthcheck to exit 1 without heartbeat",
        missing_hb.returncode,
        missing_hb.stdout,
        missing_hb.stderr,
    )
    subprocess.run(
        [
            "docker", "run", "--rm", "--network=none",
            "--cap-drop=ALL", "--security-opt=no-new-privileges:true",
            "--tmpfs", "/tmp:mode=1777", "-e", "HOME=/tmp",
            "--entrypoint", "/bin/sh", image, "-c",
            "printf 'import Mathlib.Data.Nat.Prime.Basic\\nexample : 2 + 2 <= 8 := by decide\\n' | lake env lean --stdin",
        ],
        check=True,
        timeout=240,
    )
    pin = docker(
        "run", "--rm", "--network=none", "--entrypoint", "/bin/cat", image, "/project/lean-toolchain",
    ).strip()
    assert pin.startswith("leanprover/lean4:v"), pin
    print(f"Participant image {image} verified pm-worker={version} and Mathlib ({pin})", flush=True)

    submit, worker_tok, receipt_key = [secrets.token_hex(32) for _ in range(3)]
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = f"127.0.0.1:{sock.getsockname()[1]}"

    def vpost(op, obj, tok, expected=200):
        req = Request(
            f"http://{addr}/v1/{op}",
            json.dumps(obj).encode(),
            {"Content-Type": "application/json", "Authorization": "Bearer " + tok},
        )
        try:
            with urlopen(req, timeout=20) as resp:
                assert resp.status == expected, (op, resp.status)
                return json.load(resp)
        except HTTPError as err:
            err.close()
            if err.code != expected:
                raise
            return None

    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="pm-participant-verify-")))
    os.chmod(root, 0o755)
    plans = root / "plans"
    workspace = root / "workspace"
    state = root / "state"
    for directory, mode in ((plans, 0o755), (workspace, 0o777), (state, 0o700)):
        directory.mkdir()
        os.chmod(directory, mode)
    revision = "a" * 40
    for name, data in (
        ("lean-toolchain", (pin + "\n").encode()),
        ("lake-manifest.json", b"{}"),
        (".proofmesh-revision", revision.encode()),
    ):
        target = workspace / name
        target.write_bytes(data)
        os.chmod(target, 0o644)

    server_env = dict(
        os.environ,
        PM_VERIFY_BIND=addr,
        PM_VERIFY_STATE=str(state),
        PM_VERIFY_SUBMIT_TOKEN=submit,
        PM_VERIFY_WORKER_TOKEN=worker_tok,
        PM_VERIFY_RECEIPT_KEY=receipt_key,
        PM_VERIFY_WORKER_ID="participant-worker",
        PM_VERIFY_CAPABILITY="lean4:l1",
        PM_VERIFY_ENVIRONMENT="lean436",
    )

    def start_verifier():
        proc = subprocess.Popen([str(verifier_server)], env=server_env)
        for _ in range(100):
            if proc.poll() is not None:
                raise RuntimeError(f"pm-verifier-server exited ({proc.returncode})")
            try:
                vpost("claim", {}, submit, 401)
                with urlopen(f"http://{addr}/healthz", timeout=5) as resp:
                    assert resp.status == 200 and json.load(resp) == {"ok": True}
                return proc
            except OSError:
                time.sleep(0.05)
        proc.terminate()
        proc.wait(timeout=10)
        raise RuntimeError("pm-verifier-server did not become ready")

    def stop_verifier(proc):
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    proc = start_verifier()
    proc_box = [proc]
    stack.callback(lambda: stop_verifier(proc_box[0]))

    compose_override = root / "compose.override.yml"
    compose_override.write_text(
        "\n".join([
            "services:",
            "  verifier:",
            f"    image: {json.dumps(image)}",
            "    network_mode: host",
            "    volumes:",
            f"      - {json.dumps(f'{root}:/verify:rw')}",
            "    healthcheck:",
            "      interval: 2s",
            "      start_period: 1s",
            "",
        ]),
        encoding="utf-8",
    )
    project = "pm-verifier-" + secrets.token_hex(6)
    dc = [
        "docker", "compose", "-p", project,
        "-f", str(ROOT / "deploy/verifier/compose.yml"),
        "-f", str(compose_override),
    ]
    compose_env = dict(
        os.environ,
        PM_VERIFY_URL=f"http://{addr}",
        PM_VERIFY_WORKER_TOKEN=worker_tok,
        PM_VERIFY_WORKER_ID="participant-worker",
        PM_VERIFY_PLANS="/verify/plans",
    )
    compose_active = [True]

    def stop_compose():
        if compose_active[0]:
            compose_active[0] = False
            subprocess.run(dc + ["down", "--remove-orphans", "-t", "5"], env=compose_env)

    stack.callback(stop_compose)
    try:
        subprocess.run(
            dc + ["up", "-d", "--wait", "--wait-timeout", "90"],
            env=compose_env,
            check=True,
            timeout=120,
        )
    except Exception:
        subprocess.run(dc + ["logs", "--no-color", "verifier"], env=compose_env)
        raise
    cid = subprocess.check_output(dc + ["ps", "-q", "verifier"], env=compose_env, text=True).strip()
    assert cid, "docker compose did not start verifier container"
    health = docker("inspect", "--format", "{{.State.Health.Status}}", cid)
    assert health == "healthy", f"expected healthy verifier container, got {health!r}"
    print(f"Docker Compose verifier service healthy via --healthcheck ({project})", flush=True)

    manifest_sha = hashlib.sha256(b"{}").hexdigest()
    last_rid = None
    last_result = None
    for idx, (proof, expected_outcome, expected_failure) in enumerate([
        ("by exact Nat.le_refl 99", "failed", "proof_rejected"),
        ("by decide", "passed", None),
    ]):
        source = f"theorem demo_root : 2 + 2 <= 8 := {proof}\n"
        rid = f"participant-e2e-{idx}-{secrets.token_hex(6)}"
        job = dict(
            schema_version=1,
            project_id="demo",
            bench_id="lean4-proof",
            manifest_version="1",
            request_id=rid,
            work_id="demo_root",
            work_version=1,
            delivery_id=rid,
            environment_id="lean436",
            capability="lean4:l1",
            content_sha256=hashlib.sha256(source.encode()).hexdigest(),
        )
        plan = dict(
            request=job,
            source=source,
            signatures=["theorem demo_root : 2 + 2 <= 8"],
            lean="/opt/lean/bin/lean",
            directory="/verify/workspace",
            toolchain=pin,
            revision=revision,
            manifest_sha256=manifest_sha,
        )
        plan_path = plans / (hashlib.sha256(rid.encode()).hexdigest() + ".json")
        plan_path.write_text(json.dumps(plan), encoding="utf-8")
        os.chmod(plan_path, 0o644)
        vpost("enqueue", job, worker_tok, 401)
        assert vpost("enqueue", job, submit)["status"] == "enqueued"
        assert vpost("enqueue", job, submit)["status"] == "replayed"
        vpost("complete", dict(job, outcome="passed", trusted=True), submit, 401)
        deadline = time.monotonic() + 180.0
        result = None
        while time.monotonic() < deadline:
            result = vpost("status", {"request_id": rid}, submit)
            if result["state"] == "completed":
                break
            time.sleep(0.5)
        if not result or result["state"] != "completed":
            subprocess.run(dc + ["logs", "--no-color", "verifier"], env=compose_env)
            raise AssertionError(f"verifier service did not complete job {rid}: {result}")
        signed = result["signed"]
        mac = hmac.digest(receipt_key.encode(), b"pm-verifier-v1\n" + signed["payload"].encode(), "sha256")
        assert hmac.compare_digest(mac.hex(), signed["mac"])
        receipt = json.loads(signed["payload"])
        assert all(receipt[k] == v for k, v in job.items())
        assert receipt["trusted"] is True
        assert receipt["outcome"] == expected_outcome, receipt
        assert receipt.get("failure_class") == expected_failure, receipt
        print(f"Independent Verifier receipt {rid}: {receipt['outcome']}", flush=True)
        last_rid = rid
        last_result = result
    health_after = docker("inspect", "--format", "{{.State.Health.Status}}", cid)
    assert health_after == "healthy", f"verifier health degraded after jobs: {health_after!r}"
    stop_compose()
    stop_verifier(proc_box[0])
    proc_box[0] = start_verifier()
    assert vpost("status", {"request_id": last_rid}, submit) == last_result
    print("Independent Verifier signed receipt persisted across server restart", flush=True)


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
    env = dict(os.environ, PROOFMESH_DATABASE_URL=dsn, PROOFMESH_RUST_BIND=bind,
               PROOFMESH_RUST_ALLOW_PUBLIC_BIND="1", PROOFMESH_RUST_PG_SCHEMA=schema,
               PROOFMESH_RUST_HOST_TOKEN=secrets.token_urlsafe(32), PROOFMESH_RUST_GITHUB_LOGIN="1",
               PROOFMESH_RUST_GITHUB_ENFORCED="1", PROOFMESH_OPEN_REGISTRATION="1",
               PROOFMESH_CAPABILITIES="health,runtime,tasks,mcp,github-device",
               PROOFMESH_RUST_BACKEND="lean", PROOFMESH_RUST_L1_SANDBOX="remote",
               RUST_LOG="error")
    def start_host():
        proc = subprocess.Popen([args.host], env=env)
        for _ in range(80):
            if proc.poll() is not None:
                raise RuntimeError("pm-host exited")
            try:
                request(origin, "/api/runtime")
                return proc
            except OSError:
                time.sleep(.25)
        proc.terminate()
        proc.wait(timeout=10)
        raise RuntimeError("pm-host did not become ready")

    def stop_host(proc):
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()

    subprocess.run([args.host, "--migrate"], check=True, env=env)
    if not args.client:
        # Registration negative checks consume 18 of the per-IP 20/60s auth rate-limit
        # window; isolate them in a short-lived pm-host so native device activation starts fresh.
        reg_host = start_host()
        try:
            assert request(origin, "/api/github/join")["open_registration"] is True
            exercise_registration(origin, db, service)
        finally:
            stop_host(reg_host)
    host = start_host()
    stack.callback(stop_host, host)
    assert request(origin, "/api/github/join")["open_registration"] is True
    account = request(origin, "/auth/github/account", setup, {})
    assert not account["member_id"] and not account["roles"]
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
    exercise(origin, issued["prover"]["token"], db, proxy, author)
    if args.verifier_server:
        image = args.image
        if not image:
            for line in (ROOT / "deploy/verifier/compose.yml").read_text(encoding="utf-8").splitlines():
                parts = line.strip().split()
                if len(parts) == 2 and parts[0] == "image:":
                    image = parts[1]
                    break
        assert image, "missing participant image tag"
        exercise_independent_verifier(args.verifier_server, image, stack)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--fallback", type=Path, required=True)
    parser.add_argument("--client", type=Path)
    parser.add_argument("--verifier-server", type=Path)
    parser.add_argument("--image")
    with ExitStack() as resources:
        run(parser.parse_args(), resources)
