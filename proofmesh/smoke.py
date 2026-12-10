"""Drive three simulated contributors through the real HTTP MCP transport."""

from contextlib import closing
import json
import threading
import time
from urllib.request import Request

from proofmesh.db import ProofMeshDB
from proofmesh.http_transport import build_opener
from proofmesh.guard import check_lean_source
from proofmesh.import_gap import NoRedirect
from proofmesh.pg import temporary_schema
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


# The public arithmetic fixture the CLI, smoke flows and tests drive.
TASK = "even_sum_bound"
MODULE = "Conjectures.Demo.EvenSumBound"


def seed_demo(service):
    if any(t["task_id"] == TASK for t in service.list_tasks()):
        return service.get_task_overview(TASK)
    return service.create_task(
        MODULE, "2 + 2 ≤ 8", task_id=TASK, root_node_id="demo_root",
        child_specs=[{"node_id": "sub_1", "statement": "2 + 2 ≤ 6"},
                     {"node_id": "sub_2", "statement": "6 ≤ 8"}],
        glue_proof="by\n  exact Nat.le_trans sub_1 sub_2",
    )


class Client:
    def __init__(self, base, agent_id, family, model_id="unknown"):
        self.base = base
        self.agent_id = agent_id
        self.family = family
        self.model_id = model_id
        self.counter = 0
        self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": agent_id, "version": "1"}})
        self.rpc("notifications/initialized", {}, notify=True)

    def rpc(self, method, params, *, notify=False):
        self.counter += 1
        packet = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            packet["id"] = self.counter
        request = Request(self.base + "/mcp", data=json.dumps(packet).encode(),
                          headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
        with build_opener(NoRedirect).open(request, timeout=180) as response:
            if notify:
                if response.status != 202 or response.read():
                    raise ValueError("MCP notification was not acknowledged")
                return
            reply = json.load(response)
        if reply.get("id") != self.counter or "result" not in reply:
            raise ValueError(f"MCP {method} failed: {reply}")
        return reply["result"]

    def call(self, tool, *, expect_error=False, **args):
        if tool != "list_open_nodes":
            args["agent_id"] = self.agent_id
        if tool == "claim_node":
            args.setdefault("model_id", self.model_id)
            args.update(model_family=self.family, harness=self.agent_id)
        result = self.rpc("tools/call", {"name": tool, "arguments": args})
        if result["isError"] != expect_error:
            raise ValueError(f"{tool} failed: {result}")
        payload = result["content"][0]["text"]
        try:
            return json.loads(payload)
        except json.JSONDecodeError as exc:
            raise AssertionError(f"{tool}: {payload}") from exc


def fetch_json(base, path):
    with build_opener(NoRedirect).open(f"{base}{path}", timeout=5) as response:
        return json.load(response)


def fetch(base, tail):
    return fetch_json(base, f"/api/tasks/{TASK}{tail}")


def run_flow(base, *, exercise_expiry=True, expire_lease=None, expiry_wait=6):
    root_info = fetch_json(base, "/")
    runtime_info = fetch_json(base, "/api/runtime")
    health_info = fetch_json(base, "/api/health")
    if root_info.get("api_mode") != "headless" or runtime_info.get("api_mode") != "headless":
        raise ValueError("expected headless API discovery payload on / and /api/runtime")
    if not health_info.get("ok") or health_info.get("api_mode") != "headless":
        raise ValueError(f"unexpected /api/health payload: {health_info}")
    claude = Client(base, "claude-code", "claude", "claude-opus-5")
    if len(claude.call("list_open_nodes", task_id=TASK)) != 2:
        raise ValueError("expected two open demo nodes")
    claude.call("claim_node", node_id="sub_1")
    failed = claude.call("verify_draft", node_id="sub_1", proof_body="by\n  fail", expect_error=True)
    if failed["ok"]:
        raise ValueError("failing draft unexpectedly passed")
    released = claude.call("report_failure", node_id="sub_1", failure_class="LOCAL_STUCK",
                           tried_approach="Direct proof stopped before establishing an intermediate bound.",
                           strategy_fingerprint="direct", lean_error_digest=failed["lean_error_digest"],
                           recommended_action="Split at 4.")
    if released["status"] != "OPEN":
        raise ValueError("failure report did not release node")
    if exercise_expiry:
        # Failure reports release immediately. Claim again, then vanish without a release.
        claim = claude.call("claim_node", node_id="sub_1")
        if expire_lease is not None:
            expire_lease("sub_1", claim["lease_epoch"])
        deadline = time.monotonic() + expiry_wait
        while True:
            state = next(n["status"] for n in fetch(base, "")["nodes"] if n["node_id"] == "sub_1")
            if state == "OPEN":
                break
            if time.monotonic() >= deadline:
                raise ValueError("background reconciler did not recover the lease")
            time.sleep(0.1)
    cursor = Client(base, "cursor", "cursor-demo", "gpt-6-sol")
    handoff = cursor.call("claim_node", node_id="sub_1")
    delimiter = handoff["untrusted_data_delimiter"]
    if handoff["negative_cache"][0]["strategy_fingerprint"] != f"<{delimiter}>\ndirect\n</{delimiter}>":
        raise ValueError("missing failure handoff")
    cursor.call("submit_refinement", node_id="sub_1", lease_epoch=handoff["lease_epoch"], submission_id="split", child_specs=[
        {"node_id": "sub_1_a", "statement": "2 + 2 ≤ 4"}, {"node_id": "sub_1_b", "statement": "4 ≤ 6"}],
        glue_proof="by\n  exact Nat.le_trans sub_1_a sub_1_b")
    # A new client session resumes later. The committed refinement lives on the server.
    codex = Client(base, "codex", "gpt", "gpt-5.4")
    cursor = Client(base, "cursor", "cursor-demo", "qwen4-max")
    for agent, node in [(codex, "sub_1_a"), (cursor, "sub_1_b"), (codex, "sub_2")]:
        claim = agent.call("claim_node", node_id=node)
        agent.call("verify_draft", node_id=node, proof_body="by decide")
        agent.call("submit_proof", node_id=node, proof_body="by decide",
                   lease_epoch=claim["lease_epoch"], submission_id="final")
    merged = fetch(base, "/merged")
    if merged["status"] not in ("MERGED", "PREFLIGHT_PASSED"):
        raise ValueError(merged.get("merge_error") or merged["status"])
    source = merged["merged_source"]
    guard = check_lean_source(source, allow_sorry=False, forbid_global_simp=True,
                              allowed_imports=set(handoff.get("allowed_imports", ())), target_module=MODULE)
    if not guard.ok or guard.theorem_count != 5:
        raise ValueError(f"merged file failed guard: {guard}")
    return merged


class _ExpiryDemoServer(ProofMeshHTTPServer):
    # The demo expires its abandoned claim explicitly in a private database.
    max_reconcile_interval = 0.1


def run_smoke(backend, project_dir=None, *, exercise_expiry=False, database_url=None):
    with temporary_schema(database_url, prefix="pm_smoke") as (dsn, schema), closing(
        ProofMeshDB(dsn, lease_ttl=180, schema=schema)
    ) as db:
        # Expire only the deliberately abandoned claim in this private demo schema.
        # A one-second TTL for every claim makes normal HTTP/CI delays flaky.
        def expire_lease(node_id, epoch):
            with db.transaction() as conn:
                changed = conn.execute(
                    "UPDATE nodes SET lease_expires_at=%s WHERE node_id=%s AND lease_epoch=%s AND status='LEASED'",
                    (time.time() - 1, node_id, epoch),
                ).rowcount
                if changed != 1:
                    raise ValueError("expected the abandoned demo lease")

        verifier = Verifier(backend, project_dir=project_dir)
        if not exercise_expiry:
            # The operator smoke test exercises L1 independently of deployment-specific Docker preflight.
            verifier.l2_image = None
        service = ProofMeshService(db, verifier)
        seed_demo(service)
        server_type = _ExpiryDemoServer if exercise_expiry else ProofMeshHTTPServer
        with server_type(("127.0.0.1", 0), service) as server:
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05})
            thread.start()
            try:
                return run_flow(f"http://127.0.0.1:{server.server_port}", exercise_expiry=exercise_expiry,
                                expire_lease=expire_lease if exercise_expiry else None, expiry_wait=40)
            finally:
                server.shutdown()
                thread.join()
