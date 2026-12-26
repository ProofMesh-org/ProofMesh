"""Run the participant image against real pm-host, PostgreSQL 16, independent ProofMesh-Verifier and Lean.

Linux Docker only. Start an isolated database, seed only a signed-in GitHub
session and an open public example, exercise the device, MCP and retired
verifier boundaries against pm-host, then verify real Lean + Mathlib execution
and signed receipts through the independent ProofMesh-Verifier server and
candidate participant image.
"""

import argparse
from contextlib import ExitStack, contextmanager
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


def digest(secret: str) -> str:
    return hashlib.sha256(secret.encode("utf-8")).hexdigest()


class PgConn:
    def __init__(self, dsn: str, schema: str) -> None:
        self._dsn = dsn
        self._schema = schema

    @contextmanager
    def transaction(self, write: bool = True):
        import psycopg

        conn = psycopg.connect(
            self._dsn,
            options=f"-c search_path={self._schema},public",
        )
        try:
            if not write:
                conn.read_only = True
            yield conn
            if write:
                conn.commit()
            else:
                conn.rollback()
        except BaseException:
            conn.rollback()
            raise
        finally:
            conn.close()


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
        assert conn.execute("SELECT to_regclass('invite_codes')").fetchone()[0] is None
        assert conn.execute("SELECT to_regclass('github_devices')").fetchone()[0] is None
    try:
        request(url, "/api/verifiers/heartbeat", token, {})
    except HTTPError as exc:
        body = json.load(exc)
        exc.close()
        assert exc.code == 404 and body.get("error") == "route_retired", (exc.code, body)
    else:
        raise AssertionError("retired /api/verifiers/heartbeat unexpectedly succeeded")
    print("Host confirmed migrations 0025/0026 dropped retired identity and built-in verifier tables", flush=True)
    # A reconnecting Agent can acknowledge its first delivery without polling.
    with db.transaction() as conn:
        now = time.time()
        nid = conn.execute(
            "INSERT INTO global_notices"
            "(publisher, request_key, audience, body, level, public, action, created_at, starts_at) "
            "VALUES (%s, %s, %s, %s, %s, %s, %s, %s, %s) RETURNING id",
            ("host", "maintenance", "agent", "Maintenance notice", "info", 0, "inform", now, now),
        ).fetchone()[0]
        notice = {"id": nid}
    for method in ("initialize", "tools/list"):
        feed = rpc(method)["_meta"]["proofmesh/broadcasts"]
        assert [row["id"] for row in feed["notices"]] == [notice["id"]]
        assert "request_key" not in feed["notices"][0]
    assert call("notices", action="ack", notice_id=notice["id"]) == {"acknowledged": notice["id"]}
    assert not call("notices", action="list", unread=True)["notices"]
    history = call("notices", action="list", unread=False)
    assert [row["id"] for row in history["notices"]] == [notice["id"]]
    catalog = rpc("tools/list")
    assert "proofmesh/broadcasts" not in catalog.get("_meta", {})
    tools = {tool["name"] for tool in catalog["tools"]}
    assert {"claim_node", "submit_proof", "get_verification_job", "save_checkpoint"} <= tools
    print("MCP initialized via", "client.pyz stdio" if proxy else "HTTP", flush=True)
    claim = call("claim_node", agent_id=author, model_id="gpt-6.2-sol",
                 harness="codex", task_ids=["even_sum_bound"])
    assert claim.get("node_id") == "demo_root", claim.get("reason")
    common = dict(node_id="demo_root", agent_id=author, lease_epoch=claim["lease_epoch"])
    retired_draft = rpc(
        "tools/call",
        name="submit_proof",
        arguments=dict(**common, mode="draft", proof_body="by decide", submission_id=secrets.token_hex(12)),
    )
    assert retired_draft.get("isError") is True, retired_draft
    assert "built-in verifier queue retired" in retired_draft["content"][0]["text"], retired_draft
    print("MCP submit_proof(mode=draft) failed closed on the retired built-in queue", flush=True)
    call("save_checkpoint", **common, release=True, note="Integration test", submission_id=secrets.token_hex(12))
    with db.transaction(write=False) as conn:
        assert conn.execute("SELECT status FROM nodes WHERE node_id='demo_root'").fetchone()[0] == "OPEN"
    print(f"Lease released for {author}. Built-in verifier tables and routes remain retired.", flush=True)


def exercise_auto_close(test_binary, dsn, verifier_url, submit, receipt_key):
    """Run the release candidate's ignored Rust regression in its own PG16 schema."""
    name = "auto_close_through_mcp_and_lean"
    result = subprocess.run(
        [test_binary, "--ignored", "--exact", name, "--format=pretty", "--color=never"],
        env=dict(
            PROOFMESH_DATABASE_URL=dsn,
            PROOFMESH_REQUIRE_PG_TEST="1",
            PM_VERIFY_URL=verifier_url,
            PM_VERIFY_SUBMIT_TOKEN=submit,
            PM_VERIFY_RECEIPT_KEY=receipt_key,
        ),
        stdout=subprocess.PIPE, text=True, timeout=240,
    )
    print(result.stdout, end="", flush=True)
    result.check_returncode()
    # libtest also exits successfully when a stale filter matches no tests.
    lines = [line for line in result.stdout.splitlines() if line]
    if (
        len(lines) != 3
        or lines[:2] != ["running 1 test", f"test {name} ... ok"]
        or not lines[2].startswith("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; ")
    ):
        raise RuntimeError(f"expected exactly one passing {name} and zero ignored tests")


def check_release_lean(image, pin):
    release = json.loads((ROOT / "deploy/production/release.json").read_text(encoding="utf-8"))
    expected = release["goldbach_baseline"]["lean_toolchain"]
    version = expected.removeprefix("leanprover/lean4:v")
    lean = docker(
        "run", "--rm", "--network=none", "--cap-drop=ALL",
        "--security-opt=no-new-privileges:true", "--entrypoint", "/opt/lean/bin/lean",
        image, "--version",
    )
    if pin != expected or not lean.startswith(f"Lean (version {version},"):
        raise RuntimeError(f"expected {expected}, got project {pin} and binary {lean}")


def exercise_independent_verifier(verifier_server, image, stack, *, dsn, auto_close_test):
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
    if auto_close_test is not None:
        check_release_lean(image, pin)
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
    workspace = root / "workspace"
    state = root / "state"
    for directory, mode in ((workspace, 0o777), (state, 0o700)):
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
        # The auto-close fixture validates the signed receipt against this exact ID.
        PM_VERIFY_WORKER_ID="worker" if auto_close_test is not None else "participant-worker",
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
        PM_VERIFY_WORKER_ID=server_env["PM_VERIFY_WORKER_ID"],
        # Exercise the data-only remote payload path. The image entrypoint
        # derives the local Lean baseline and leaves executable/workspace
        # paths inside the container.
        PM_VERIFY_PLANS="",
        PM_VERIFY_LEAN_MEMORY_MB="8192",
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
        vpost("enqueue-lean", job, worker_tok, 401)
        payload = dict(
            request=job,
            source=source,
            signatures=["theorem demo_root : 2 + 2 <= 8"],
            allowed_imports=[],
            target_module=None,
        )
        assert vpost("enqueue-lean", payload, submit)["status"] == "enqueued"
        assert vpost("enqueue-lean", payload, submit)["status"] == "replayed"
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
        if (
            receipt.get("trusted") is not True
            or receipt.get("outcome") != expected_outcome
            or receipt.get("failure_class") != expected_failure
        ):
            subprocess.run(dc + ["logs", "--no-color", "verifier"], env=compose_env)
            raise AssertionError(
                "participant receipt mismatch: "
                + json.dumps(
                    {
                        "trusted": receipt.get("trusted"),
                        "outcome": receipt.get("outcome"),
                        "failure_class": receipt.get("failure_class"),
                        "compiler_checked": receipt.get("compiler_checked"),
                        "execution_class": receipt.get("execution_class"),
                        "diagnostic": receipt.get("diagnostic"),
                    },
                    sort_keys=True,
                )
            )
        print(f"Independent Verifier receipt {rid}: {receipt['outcome']}", flush=True)
        last_rid = rid
        last_result = result
    if auto_close_test is not None:
        exercise_auto_close(auto_close_test, dsn, compose_env["PM_VERIFY_URL"], submit, receipt_key)
    health_after = docker("inspect", "--format", "{{.State.Health.Status}}", cid)
    assert health_after == "healthy", f"verifier health degraded after jobs: {health_after!r}"
    stop_compose()
    stop_verifier(proc_box[0])
    proc_box[0] = start_verifier()
    assert vpost("status", {"request_id": last_rid}, submit) == last_result
    print("Independent Verifier signed receipt persisted across server restart", flush=True)


def exercise_pat_auth(origin, db):
    def seed_member(uid, login, roles):
        secret = "pm_web_" + secrets.token_urlsafe(32)
        with db.transaction() as conn:
            conn.execute(
                "INSERT INTO github_members(github_id,login,member_id,roles,joined_at) VALUES(%s,%s,%s,%s,%s)",
                (uid, login, login, json.dumps(roles), time.time()),
            )
            conn.execute(
                "INSERT INTO github_sessions VALUES(%s,%s,%s,%s)",
                (digest(secret), uid, login, time.time() + 900),
            )
        return secret

    def call_pat(path, token, body=None, expected=200, cookie=False):
        headers = {"Content-Type": "application/json"}
        if token:
            if cookie:
                headers["Cookie"] = "__Host-proofmesh_session=" + token
            else:
                headers["Authorization"] = "Bearer " + token
        data = json.dumps(body).encode() if body is not None else None
        try:
            with urlopen(Request(origin + path, data=data, headers=headers), timeout=15) as resp:
                assert resp.status == expected, (path, resp.status, expected)
                return json.load(resp)
        except HTTPError as exc:
            exc.close()
            assert exc.code == expected, (path, exc.code, expected)
            return None

    for retired in ("/api/github/join", "/api/invites/redeem", "/auth/github/device/activate"):
        call_pat(retired, None, {}, expected=404)

    basic = seed_member(101, "basic", ["draft_verifier", "prover"])
    removed = seed_member(104, "removed", [])

    call_pat("/api/me/tokens", None, {"label": "anon"}, expected=401)
    call_pat("/api/me/tokens", "pm_web_" + secrets.token_urlsafe(32), {"label": "bogus"}, expected=401)
    call_pat("/api/me/tokens", basic, {"label": "csrf"}, expected=403, cookie=True)
    call_pat("/api/me/tokens", basic, {"label": "esc-admin", "roles": ["admin"]}, expected=403)
    call_pat("/api/me/tokens", basic, {"label": "esc-plan", "roles": ["planner"]}, expected=403)
    call_pat("/api/me/tokens", removed, {"label": "gone", "roles": ["member"]}, expected=401)

    minted = call_pat(
        "/api/me/tokens",
        basic,
        {"label": "e2e-check", "roles": ["member"], "expires_hours": 24.0},
        expected=201,
    )
    assert minted["token"].startswith("pmt_"), minted
    assert minted["roles"] == ["prover"], minted
    listed = call_pat("/api/me/tokens", basic, expected=200)
    assert any(row["token_id"] == minted["token_id"] and "token" not in row for row in listed)
    revoked = call_pat(f"/api/me/tokens/{minted['token_id']}/revoke", basic, {}, expected=200)
    assert revoked["active"] is False
    print("Simplified GitHub Web Session + pmt_ PAT safeguards passed", flush=True)


def run(args, stack):
    if args.auto_close_test is not None and not args.verifier_server:
        raise ValueError("--auto-close-test requires --verifier-server")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        bind = f"127.0.0.1:{sock.getsockname()[1]}"
    origin = "http://" + bind
    dsn = database(stack)
    schema = "pm_e2e_" + secrets.token_hex(6)

    # Supply ephemeral App settings to enable session validation. No OAuth request is sent.
    os.environ.update(PROOFMESH_GITHUB_CLIENT_ID=secrets.token_hex(10),
                      PROOFMESH_GITHUB_CLIENT_SECRET=secrets.token_hex(24))
    env = dict(os.environ, PROOFMESH_DATABASE_URL=dsn, PROOFMESH_RUST_BIND=bind,
               PROOFMESH_RUST_PG_SCHEMA=schema,
               PROOFMESH_RUST_HOST_TOKEN=secrets.token_urlsafe(32), PROOFMESH_RUST_GITHUB_LOGIN="1",
               PROOFMESH_ORIGIN="https://proofmesh.test",
               PROOFMESH_OPEN_REGISTRATION="1",
               PROOFMESH_CAPABILITIES="health,runtime,tasks,mcp,agents",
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
    db = PgConn(dsn, schema)
    web_session = "pm_web_" + secrets.token_urlsafe(32)
    with db.transaction() as conn:
        conn.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,allowed_imports)
            VALUES ('even_sum_bound','Conjectures.Demo.EvenSumBound','2 + 2 ≤ 8','["Mathlib.Data.Nat.Prime.Basic"]','lean','["Mathlib.Data.Nat.Prime.Basic"]')""")
        conn.execute("""INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('even_sum_bound','demo_root','OPEN','2 + 2 ≤ 8','["Mathlib.Data.Nat.Prime.Basic"]')""")
        conn.execute(
            "INSERT INTO github_members(github_id,login,member_id,roles,joined_at) VALUES(%s,%s,%s,%s,%s)",
            (456, "member", "member", '["draft_verifier","prover"]', time.time()),
        )
        conn.execute(
            "INSERT INTO github_sessions VALUES(%s,%s,%s,%s)",
            (digest(web_session), 456, "member", time.time() + 900),
        )
    host = start_host()
    stack.callback(stop_host, host)
    if not args.client:
        exercise_pat_auth(origin, db)
    account = request(origin, "/auth/github/account", web_session, {})
    assert account["member_id"] == "member" and set(account["roles"]) == {"prover", "draft_verifier"}, account
    issued = request(
        origin,
        "/api/me/tokens",
        web_session,
        {"label": "e2e-prover", "roles": ["member"], "expires_hours": 24.0},
    )
    prover_pat = issued["token"]
    assert prover_pat.startswith("pmt_"), issued
    print("GitHub Web Session account check and pmt_ PAT issuance passed", flush=True)
    author = "member"
    proxy = None
    if args.client:
        home = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        installed = home / "client.pyz"
        shutil.copyfile(args.client, installed)
        prover_file = home / "prover.token"
        prover_file.write_text(prover_pat + "\n", encoding="utf-8")
        os.chmod(prover_file, 0o600)
        proxy = stack.enter_context(subprocess.Popen(
            [sys.executable, "-I", installed, "mcp", "--url", origin + "/mcp", "--token-file", prover_file],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8"))
        stack.callback(proxy.terminate)
    exercise(origin, prover_pat, db, proxy, author)
    if args.verifier_server:
        image = args.image
        if not image:
            for line in (ROOT / "deploy/verifier/compose.yml").read_text(encoding="utf-8").splitlines():
                parts = line.strip().split()
                if len(parts) == 2 and parts[0] == "image:":
                    image = parts[1]
                    break
        assert image, "missing participant image tag"
        exercise_independent_verifier(
            args.verifier_server, image, stack, dsn=dsn, auto_close_test=args.auto_close_test,
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", type=Path, required=True)
    parser.add_argument("--fallback", type=Path, required=False, help=argparse.SUPPRESS)
    parser.add_argument("--client", type=Path)
    parser.add_argument("--verifier-server", type=Path)
    parser.add_argument("--auto-close-test", type=Path, help="require the pg_refinement_keep_child test binary")
    parser.add_argument("--image")
    with ExitStack() as resources:
        run(parser.parse_args(), resources)
