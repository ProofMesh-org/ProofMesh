"""Disposable Linux integration. Run from Host root with the Verifier bin dir and Lean bin dir."""
import contextlib
import hashlib
import os
from pathlib import Path
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import time
from urllib.request import urlopen


def address():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return f"127.0.0.1:{s.getsockname()[1]}"


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(5)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait()


def run(bins, lean):
    with contextlib.ExitStack() as stack:
        tmp = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        project = tmp / "project"
        project.mkdir()
        cache = tmp / "cache"
        cache.mkdir(mode=0o700)
        pin = "leanprover/lean4:v4.36.0"
        (project / "lean-toolchain").write_text(pin)
        (project / ".proofmesh-revision").write_text("a" * 40)
        (project / "lakefile.toml").write_text('name = "closure"\n')
        sp.run([lean / "lake", "update"], cwd=project, env={}, check=True, timeout=30)
        manifest = hashlib.sha256((project / "lake-manifest.json").read_bytes()).hexdigest()
        password = secrets.token_hex(24)
        cid = sp.check_output(["docker", "run", "-d", "--rm", "--pull=never", "-e",
                               "POSTGRES_PASSWORD", "-p", "127.0.0.1::5432", "postgres:16"],
                              env=dict(os.environ, POSTGRES_PASSWORD=password), text=True).strip()
        stack.callback(sp.run, ["docker", "stop", "-t", "2", cid], check=True)
        port = sp.check_output(["docker", "port", cid, "5432/tcp"], text=True).strip().split(":")[-1]
        host = {k: v for k, v in os.environ.items() if not k.startswith(("PM_", "PROOFMESH_"))}
        host.update(PROOFMESH_DATABASE_URL=f"postgresql://postgres:{password}@127.0.0.1:{port}/postgres",
                    PROOFMESH_REQUIRE_PG_TEST="1")
        for _ in range(60):
            if not sp.call(["docker", "exec", cid, "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
                           stdout=sp.DEVNULL):
                break
            time.sleep(0.5)
        else:
            raise RuntimeError("temporary PostgreSQL did not start")
        test = ["cargo", "test", "--locked", "--offline", "--manifest-path", "rust/Cargo.toml",
                "-p", "pm-service", "--test", "pg_merge"]
        sp.run(test, env=host, check=True, timeout=240)
        host.update(PM_ENABLE_CLOSURE_V1="1", PM_CLOSURE_TOOLCHAIN=pin,
                    PM_CLOSURE_LAKE_MANIFEST_SHA256=manifest, PM_CLOSURE_PROJECT_REVISION="a" * 40,
                    PM_CLOSURE_WORKER_ID="closure-test", PM_CLOSURE_ENVIRONMENT="lean436")
        for lane, cap, prefix in [("l1", "lean4:l1", "PM_TEST_L1_"),
                                  ("closure", "lean4:closure-v1", "PM_CLOSURE_")]:
            addr = address()
            url = "http://" + addr
            key, submit, worker = (secrets.token_hex(32) for _ in range(3))
            state = tmp / lane
            state.mkdir()
            host.update({prefix+"URL": url, prefix+"SUBMIT_TOKEN": submit, prefix+"RECEIPT_KEY": key})
            common = dict(PM_VERIFY_WORKER_ID=lane+"-test", PM_VERIFY_WORKER_TOKEN=worker,
                          PM_VERIFY_CAPABILITY=cap, PM_VERIFY_ENVIRONMENT="lean436")
            server = sp.Popen([bins / "pm-verifier-server"], env=dict(
                common, PM_VERIFY_BIND=addr, PM_VERIFY_STATE=str(state),
                PM_VERIFY_SUBMIT_TOKEN=submit, PM_VERIFY_RECEIPT_KEY=key))
            stack.callback(stop, server)
            for _ in range(100):
                try:
                    with urlopen(url + "/healthz", timeout=1):
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("verifier startup failed")
            proc = sp.Popen([bins / "pm-worker", "--service"], env=dict(
                common, PM_VERIFY_URL=url, PM_VERIFY_LEAN_BIN=str(lean / "lean"),
                PM_VERIFY_LAKE_BIN=str(lean / "lake"), PM_VERIFY_LEAN_DIR=str(project),
                PM_VERIFY_PROJECT_REVISION="a" * 40, PM_VERIFY_LEAN_TOOLCHAIN=pin,
                PM_VERIFY_LAKE_MANIFEST_SHA256=manifest, PM_CLOSURE_CACHE=str(cache),
                PM_VERIFY_HEARTBEAT_FILE=str(state / "hb")))
            stack.callback(stop, proc)
        sp.run(test + ["--features", "pm-service/closure-e2e",
                       "live_closure_precedes_independent_full", "--", "--exact", "--nocapture"],
               env=host, check=True, timeout=160)
        artifacts = list(cache.rglob("*.olean"))
        if len(artifacts) != 5:
            raise AssertionError(f"expected one leaf plus four diamond artifacts, got {len(artifacts)}")


if __name__ == "__main__":
    run(*(Path(p).resolve() for p in sys.argv[1:]))
