"""Exercise get_task_summary over the Rust MCP route and the released Python fallback."""

from contextlib import ExitStack, closing
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
from threading import Thread
import time

# Run with the compatibility Host checkout on PYTHONPATH (see ci-rust.yml).
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def call_tool(port, token, name, **arguments):
    body = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}
    with closing(HTTPConnection("127.0.0.1", port, timeout=10)) as conn:
        conn.request("POST", "/mcp", json.dumps(body), headers={
            "Authorization": f"Bearer {token}", "Content-Type": "application/json",
        })
        response = conn.getresponse()
        assert response.status == 200, (name, response.status)
        reply = json.load(response)
    assert "error" not in reply, (name, reply.get("error"))
    result = reply["result"]
    assert not result["isError"], (name, result["content"])
    return json.loads(result["content"][0]["text"])


def check(binary):
    token = secrets.token_urlsafe(32)
    with ExitStack() as stack:
        dsn, schema = stack.enter_context(temporary_schema(prefix="pm_summary"))
        db = stack.enter_context(closing(ProofMeshDB(dsn, schema=schema)))
        service = ProofMeshService(db, Verifier("mock"))
        service.create_task("Conjectures.Demo.Summary", "True", task_id="contract", root_node_id="root")
        upstream = stack.enter_context(ProofMeshHTTPServer(("127.0.0.1", 0), service, token=token))
        thread = Thread(target=upstream.serve_forever, kwargs={"poll_interval": 0.05})
        thread.start()
        stack.callback(thread.join)
        stack.callback(upstream.shutdown)

        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            port = reservation.getsockname()[1]
        env = {**os.environ, "PROOFMESH_RUST_BIND": f"127.0.0.1:{port}",
               "PROOFMESH_RUST_ROUTES": "mcp", "PROOFMESH_RUST_HOST_TOKEN": token,
               "PROOFMESH_RUST_PG_SCHEMA": schema, "PROOFMESH_DATABASE_URL": dsn,
               "PROOFMESH_RUST_BACKGROUND_TASKS": "0",
               "PROOFMESH_FALLBACK_UPSTREAM": f"http://127.0.0.1:{upstream.server_port}"}
        # Upgrade the legacy fixture using the same binary that will serve it.
        subprocess.run([binary, "--migrate"], env=env, check=True, timeout=60)
        host = stack.enter_context(subprocess.Popen([binary], env=env))
        stack.callback(host.kill)
        deadline = time.monotonic() + 15
        while True:
            if host.poll() is not None:
                raise RuntimeError(f"pm-host exited during startup ({host.returncode})")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=1):
                    break
            except ConnectionRefusedError:
                if time.monotonic() >= deadline:
                    raise TimeoutError("pm-host did not start listening")
                time.sleep(0.05)

        before = call_tool(port, token, "get_task_summary", task_id="contract")
        assert (before["counts"]["OPEN"], before["paused_count"]) == (1, 0), before
        call_tool(port, token, "set_node_dispatch", node_ids=["root"], paused=True,
                  reason="summary contract", category="MANUAL")
        after = call_tool(port, token, "get_task_summary", task_id="contract")
        assert (after["counts"]["OPEN"], after["paused_count"]) == (0, 1), after
        detail = call_tool(port, token, "get_task_summary", task_id="contract", node_id="root")
        assert (detail["node"]["node_id"], detail["node"]["status"]) == ("root", "OPEN"), detail


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve())
    print("PASS get_task_summary via pm-host and Python fallback")
