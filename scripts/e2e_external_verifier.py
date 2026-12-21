"""Run Host + ProofMesh-Verifier + Lean against an isolated PostgreSQL 16."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


def address():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return "127.0.0.1:" + str(sock.getsockname()[1])


def wait(check):
    for _ in range(120):
        try:
            if value := check():
                return value
        except URLError:
            pass
        time.sleep(0.15)
    raise TimeoutError("service or job did not become ready")


def api(url, token=None, payload=None, expected=(200, 202)):
    request = Request(url, headers={"Content-Type": "application/json"})
    if token:
        request.add_header("Authorization", "Bearer " + token)
    if payload is not None:
        request.data = json.dumps(payload).encode()
    try:
        response = urlopen(request, timeout=5)
    except HTTPError as exc:
        response = exc
    with response:
        data = response.read()
        if response.status not in expected:
            raise RuntimeError(url, response.status, data[:400])
        if response.status >= 400:
            return response.status
        return json.loads(data) if data.startswith(b"{") else response.status


@contextmanager
def postgres():
    password = secrets.token_hex(32)
    container = subprocess.check_output([
        "docker", "run", "--rm", "-d", "--tmpfs", "/var/lib/postgresql/data:rw",
        "-p", "127.0.0.1::5432", "-e", "POSTGRES_PASSWORD", "postgres:16-alpine",
    ], env=dict(os.environ, POSTGRES_PASSWORD=password), text=True).strip()
    try:
        endpoint = subprocess.check_output(
            ["docker", "port", container, "5432/tcp"], text=True
        ).strip()

        def sql(query):
            return subprocess.check_output([
                "docker", "exec", "-i", container, "psql", "-U", "postgres",
                "-At", "-v", "ON_ERROR_STOP=1",
            ], input=query, text=True).strip()

        wait(lambda: subprocess.run([
            "docker", "exec", container, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"
        ], capture_output=True).returncode == 0)
        yield f"postgresql://postgres:{password}@{endpoint}/postgres", sql
    finally:
        subprocess.run(["docker", "stop", "-t", "1", container], check=True, stdout=subprocess.DEVNULL)


@contextmanager
def service(binary, env, health):
    proc = subprocess.Popen([binary], env=env)
    try:
        def ready():
            if proc.poll() is not None:
                raise RuntimeError(binary.name + " exited")
            return api(health)
        wait(ready)
        yield
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=15)


def main(host, verifier, worker, lean, root, db, sql):
    state, plans, workspace = [root / name for name in ("state", "plans", "workspace")]
    for directory in (state, plans, workspace):
        directory.mkdir(mode=0o700)
    plans.chmod(0o2750)
    toolchain = "leanprover/lean4:v4.36.0"
    (workspace / "lean-toolchain").write_text(toolchain)
    (workspace / "lake-manifest.json").write_bytes(b"{}")
    (workspace / ".proofmesh-revision").write_text("a" * 40)
    template = root / "template.json"
    template.write_text(json.dumps(dict(
        lean=str(lean.resolve()), directory=str(workspace), toolchain=toolchain,
        revision="a" * 40, manifest_sha256=hashlib.sha256(b"{}").hexdigest(),
    )))
    submit, execute, key, alice, bob = (secrets.token_hex(32) for _ in range(5))
    bind, queue = address(), address()
    base, remote = "http://" + bind, "http://" + queue
    common = dict(PM_VERIFY_WORKER_ID="worker", PM_VERIFY_ENVIRONMENT="lean436",
                  PM_VERIFY_SUBMIT_TOKEN=submit, PM_VERIFY_RECEIPT_KEY=key)
    server_env = dict(common, PM_VERIFY_BIND=queue, PM_VERIFY_STATE=str(state),
                      PM_VERIFY_WORKER_TOKEN=execute, PM_VERIFY_CAPABILITY="lean4:l1")
    worker_env = dict(PM_VERIFY_WORKER_ID="worker", PM_VERIFY_WORKER_TOKEN=execute,
                      PM_VERIFY_URL=remote, PM_VERIFY_PLANS=str(plans))
    host_env = dict(common, PROOFMESH_DATABASE_URL=db, PROOFMESH_RUST_BIND=bind,
                    PROOFMESH_RUST_MEMBER_TOKENS=f"alice:{alice}:prover;bob:{bob}:prover",
                    PROOFMESH_CAPABILITIES="core", PROOFMESH_RUST_BACKGROUND_TASKS="1",
                    PROOFMESH_EXTERNAL_VERIFIER="1", PM_VERIFY_URL=remote,
                    PM_VERIFY_PLANS=str(plans), PM_VERIFY_LEAN_TEMPLATE=str(template))
    subprocess.run([host, "--migrate"], env=host_env, check=True)
    sql("""
        INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
        VALUES ('smoke','Smoke','True','[]','lean');
        INSERT INTO nodes(node_id,task_id,statement,imports)
        VALUES ('smoke_root','smoke','True','[]');
    """)

    def mcp(name, **arguments):
        data = api(base + "/mcp", alice, dict(jsonrpc="2.0", id=1, method="tools/call",
                   params=dict(name=name, arguments=arguments)))
        assert "result" in data, data
        return json.loads(data["result"]["content"][0]["text"])

    def run_worker():
        subprocess.run([worker, "--service-once", "--capability", "lean4:l1",
                        "--environment", "lean436"], env=worker_env, check=True, timeout=90)

    jobs = base + "/api/verification-jobs"
    health = base + "/api/runtime"
    node = "smoke_root"

    def queued(job):
        job_id = job["job_id"]
        assert job["pending"]
        url = jobs + "/" + job_id
        api(url, bob, expected=(403, 404))
        wait(lambda: api(remote + "/v1/status", submit,
                         {"request_id": job_id}, (200, 404)) != 404)
        [plan] = plans.glob("*.json")
        assert plan.stat().st_mode & 0o777 == 0o640
        return url

    def finished(url, success, status):
        wait(lambda: not api(url, alice)["pending"])
        result = api(url, alice)
        assert result["result"]["ok"] is success, result
        assert "signed" not in result and "signed" not in result["result"]
        assert mcp("get_verification_job", job_id=result["job_id"]) == result
        if result["submission_id"] == "sample-bad":
            assert result["result"]["errors"] == ["Lean proof rejected"], result
        if result["submission_id"] == "sample-stale":
            assert result["result"]["errors"] == ["lease no longer active"], result
        assert sql("SELECT status FROM nodes WHERE node_id='smoke_root'") == status
        print(result["operation"], result["status"], status, flush=True)

    with service(verifier, server_env, remote + "/healthz"):
        with service(host, host_env, health):
            claim = mcp("claim_node", node_id=node, model_id="gpt-5",
                        harness="codex", harness_version="1.0")
            args = dict(node_id=node, lease_epoch=claim["lease_epoch"], proof_body="by trivial")
            draft = dict(args, operation="verify_draft", submission_id="sample-draft")
            job = api(jobs, alice, draft)
            url = queued(job)
            replay = mcp("submit_proof", **args, mode="draft", submission_id="sample-draft")
            assert replay["job_id"] == job["job_id"]
            assert sql("SELECT verify_attempts_used FROM nodes WHERE node_id='smoke_root'") == "1"
            api(jobs, alice, dict(draft, proof_body="by simp"), (409,))
            run_worker()
            finished(url, True, "LEASED")
            rejected = mcp("submit_proof", **dict(args, proof_body="by exact False.elim"),
                           mode="final", submission_id="sample-bad")
            url = queued(rejected)
            run_worker()
            finished(url, False, "LEASED")
            stale = mcp("submit_proof", **args, mode="final", submission_id="sample-stale")
            url = queued(stale)
        run_worker()
        # A signed pass for a released lease must never settle the next lease.
        disabled = dict(host_env, PROOFMESH_EXTERNAL_VERIFIER="0")
        with service(host, disabled, health):
            api(jobs, alice, draft, (503,))
            mcp("save_checkpoint", node_id=node, checkpoint="by trivial", release=True)
            new_claim = mcp("claim_node", node_id=node, model_id="gpt-5",
                            harness="codex", harness_version="1.0")
            assert new_claim["lease_epoch"] > args["lease_epoch"]
            args["lease_epoch"] = new_claim["lease_epoch"]
        with service(host, host_env, health):
            finished(url, False, "LEASED")
            final = mcp("submit_proof", **args, mode="final", submission_id="sample-good")
            url = queued(final)
        run_worker()
        with service(host, host_env, health):
            finished(url, True, "VERIFIED")
            replay = mcp("submit_proof", **args, mode="final", submission_id="sample-good")
            assert replay["job_id"] == final["job_id"] and not replay["pending"]
            assert sql("SELECT merge_version FROM tasks WHERE task_id='smoke'") == "1"
            assert sql("SELECT count(*) FROM submission_receipts WHERE operation='external_pending'") == "0"
            assert sql("""
                SELECT count(*) FROM submission_receipts
                WHERE operation LIKE 'external_result:%'
                AND result_json::jsonb->'signed'->>'mac' IS NOT NULL
            """) == "3"
            assert not list(plans.glob("*.json"))
            print("external verification with Host restart passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, postgres() as (dsn, query):
        main(*map(Path, sys.argv[1:]), Path(tmp), dsn, query)
