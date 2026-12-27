"""Exercise actual Host, PG16, trusted queue and worker binaries with toy Lean data.

Run with a disposable database (Docker loopback), no external service credentials.
Lean and Lake are real. The guard and checklemma default to the Verifier repo's
fixtures. Pass an admitted local toolkit or certificate workspace to use the real
tools. Only the test harness reads the database for ledger assertions.
"""
from __future__ import annotations

import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request, urlopen

import psycopg

from e2e_project_workbenches import docker_postgres, free_port, http_call, start_pm_host, stop_proc

REPO = Path(__file__).resolve().parents[1]
_LANE_CONTRACT = json.loads(
    (REPO / "contracts/verifier-lanes-v1.json").read_text(encoding="utf-8")
)
ALL_DELIVERY_LANES = {
    entry["lane"]: (entry["capability"], entry["delivery_kind"])
    for entry in _LANE_CONTRACT["lean_lanes"]
    if entry.get("delivery_kind") is not None
}
LANES = {
    lane: ALL_DELIVERY_LANES[lane]
    for lane in ("L1", "AXIOMS", "L2", "CERTIFICATE", "BUILD_L1", "BUILD_L2")
}
MANIFEST = json.loads((REPO / "deploy/lean4-delivery.example.json").read_text(encoding="utf-8"))
TARGET = "Conjectures.Demo.Test"
DEMO = "theorem exampleGoal : True := by trivial\n"
PIN = "leanprover/lean4:v4.36.0"


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def wait_until(probe, what: str, *, detail=None):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        if value := probe():
            return value
        time.sleep(0.08)
    suffix = f", last observation: {detail()}" if detail else ""
    raise AssertionError(f"timeout waiting for {what}{suffix}")


def wait_for_pool(read_snapshot, *, check_capacity: bool):
    # A stats refresh may still include a lease that just finished. Never
    # combine the worker roster from one sample with capacity from another.
    pending = {}

    def ready():
        snapshot = read_snapshot()
        active = {
            w["worker_id"]: w.get("effective_kinds")
            for w in snapshot["workers"]
            if w["status"] == "ONLINE" and w["trusted"]
        }
        pending.clear()
        for lane in LANES:
            kinds = active.get("demo-" + lane)
            if kinds != [lane] and not (lane == "L1" and kinds == ["L1", "L1_MATHLIB"]):
                pending[lane] = "missing or mismatched trusted worker"
            elif check_capacity:
                capacity = snapshot["capacity"][lane]
                observed = (capacity["workers"], capacity["free_slots"])
                if observed != (1, 1):
                    pending[lane] = observed
        return not pending

    wait_until(ready, "trusted worker statistics", detail=lambda: pending)


class Queue:
    def __init__(self, stack, root, args, lane):
        self.lane = lane
        self.real_guard = args.toolkit_bin is not None
        self.cap, self.kind = LANES[lane]
        self.environment = "lean436:" + lane.lower().replace("_", "-")
        self.addr = f"127.0.0.1:{free_port()}"
        self.url = "http://" + self.addr
        submit, execute, key = (secrets.token_hex(32) for _ in range(3))
        self.base = dict(PM_VERIFY_URL=self.url, PM_VERIFY_CAPABILITY=self.cap,
                         PM_VERIFY_ENVIRONMENT=self.environment, PM_VERIFY_WORKER_ID="demo-" + lane)
        self.host_env = dict(self.base, PM_VERIFY_SUBMIT_TOKEN=submit, PM_VERIFY_RECEIPT_KEY=key)
        self.state = root / lane
        self.state.mkdir()
        project = self.state / "project"
        project.mkdir()
        (project / "lean-toolchain").write_text(PIN)
        (project / ".proofmesh-revision").write_text("a" * 40)
        (project / "lakefile.toml").write_text('name = "lane"\n[[lean_lib]]\nname = "Example"\n')
        lake = args.lean.with_name("lake")
        subprocess.run([lake, "update"], check=True, env={}, cwd=project, timeout=30)
        self.worker = args.verifier / "target/debug/pm-worker"
        self.worker_env = dict(
            self.base, PM_VERIFY_WORKER_TOKEN=execute, PM_VERIFY_LEAN_BIN=str(args.lean),
            PM_VERIFY_LAKE_BIN=str(lake), PM_VERIFY_LEAN_DIR=str(project),
            PM_VERIFY_HEARTBEAT_FILE=str(self.state / "heartbeat"),
            PM_VERIFY_LEAN_TOOLCHAIN=PIN, PM_VERIFY_PROJECT_REVISION="a" * 40,
            PM_VERIFY_LAKE_MANIFEST_SHA256=sha((project / "lake-manifest.json").read_bytes()),
            PM_VERIFY_SANDBOX=os.environ.get("PM_VERIFY_SANDBOX", "unsafe-none"),
        )
        fixtures = args.verifier / "rust/crates/pm-executor/tests/fixtures"
        if lane.startswith("BUILD"):
            self.worker_env["PM_VERIFY_BUILD_MODULES"] = "Example"
            (project / "Example.lean").write_text(DEMO)
        if lane == "L2" and self.real_guard:
            self.worker_env.update(PM_VERIFY_TOOLKIT_BIN=str(args.toolkit_bin),
                                   PM_VERIFY_TOOLKIT_REPO=str(args.toolkit_repo))
        elif lane == "L2":
            (project / "guard-mode").write_text("success")
            self.worker_env.update(PM_VERIFY_TOOLKIT_BIN=str(fixtures / "toolkit.sh"),
                                   PM_VERIFY_TOOLKIT_REPO=str(project))
        if lane == "CERTIFICATE" and args.certificate_workspace:
            directory = args.certificate_workspace
            self.worker_env.update(
                PM_VERIFY_LEAN_DIR=str(directory),
                PM_VERIFY_PROJECT_REVISION=(directory / ".proofmesh-revision").read_text().strip(),
                PM_VERIFY_LAKE_MANIFEST_SHA256=sha((directory / "lake-manifest.json").read_bytes()),
                PM_VERIFY_LEAN_MEMORY_MB="8192", PM_VERIFY_LEAN_TIMEOUT_SECS="300",
            )
        elif lane == "CERTIFICATE":
            checker = project / ".lake/build/bin/checklemma"
            checker.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(fixtures / "certificate.sh", checker)
            (project / "scenario").write_text("ok")
        self.server = args.verifier / "target/debug/pm-verifier-server"
        self.server_env = dict(self.host_env, PM_VERIFY_WORKER_TOKEN=execute, PM_VERIFY_STATE=str(self.state),
                               PM_VERIFY_BIND=self.addr, PM_VERIFY_LEASE_TTL_SECS="5")
        self.start(stack)

    def start(self, stack):
        self.proc = subprocess.Popen([self.server], env=self.server_env)
        stack.callback(stop_proc, self.proc)

        def ready():
            assert self.proc.poll() is None
            try:
                with urlopen(self.url + "/healthz", timeout=1) as r:
                    return json.load(r)["ok"]
            except OSError:
                return False

        wait_until(ready, "verifier " + self.lane)

    def host_options(self):
        options = dict(self.host_env, PM_VERIFY_RECONCILE_INTERVAL_MS="150")
        options.pop("PM_VERIFY_CAPABILITY")
        options["PM_VERIFY_PROJECT_ID"] = "alpha"
        return {k.replace("PM_VERIFY_", "PM_VERIFY_" + self.lane + "_"): v for k, v in options.items()}

    def once(self):
        subprocess.run([self.worker, "--service-once"], env=self.worker_env, check=True, timeout=320)

    def request(self, op, data, *, worker=False, expected=200):
        headers = {"Content-Type": "application/json"}
        if worker:
            token = self.worker_env["PM_VERIFY_WORKER_TOKEN"]
            headers.update({"x-pm-worker-id": self.base["PM_VERIFY_WORKER_ID"],
                            "x-pm-environment": self.environment, "x-pm-capability": self.cap})
        else:
            token = self.host_env["PM_VERIFY_SUBMIT_TOKEN"]
        req = Request(self.url + "/v1/" + op, json.dumps(data).encode(),
                      dict(headers, Authorization="Bearer " + token))
        try:
            with urlopen(req, timeout=5) as r:
                assert r.status == expected
                return json.load(r)
        except HTTPError as e:
            if e.code != expected:
                raise
            return None

    def submit(self, api, project="alpha", suffix=""):
        name = self.lane + suffix
        if self.lane.startswith("BUILD"):
            spec = dict(target_module="Example", build_tier=self.lane, module_source_sha256=sha(DEMO.encode()))
            content = DEMO
        else:
            spec = dict(frozen_statement=f"theorem {TARGET} : True", imports=[] if self.real_guard else ["Init"],
                        allowed_imports=["Conjectures.Demo.A", "Conjectures.Demo.B"]
                        if self.lane in {"L1", "L2"} and not self.real_guard else [])
            content = json.dumps({"proof_body": "by trivial"})
        path = "/" + project + "/work"
        api("Plan", "POST", path, dict(work_id=name, bench_id="lean4-proof", manifest_version=MANIFEST["version"],
                                      kind="module" if self.lane.startswith("BUILD") else "theorem_node",
                                      title=name, spec=spec))
        path += "/" + name
        claim = api("Ada", "POST", path + "/claim", dict(work_version=1, expected_epoch=0))
        body = dict(work_version=1, lease_epoch=claim["lease_epoch"], request_id=name,
                    kind=self.kind, input_fingerprint="sha256:" + "a" * 64,
                    config_sha256="a" * 64, evidence_level="numerical", content=content)
        delivery = api("Ada", "POST", path + "/deliveries", body)
        assert api("Ada", "POST", path + "/deliveries", body) == delivery
        return delivery["delivery_id"]

    def compare(self, shadow, base, secret, delivery, api):
        config = dict(host=base.removesuffix("/api/v4/projects"), project_id="alpha",
                      bench_id="lean4-proof", capability=self.cap, environment_id=self.environment,
                      send_lean_payload=True)
        scope = self.state / "scope.json"
        path = "/alpha/deliveries/" + delivery
        before = api("Plan", "GET", path)

        def call(op, extra=None, denied=False):
            scope.write_text(json.dumps({**config, **(extra or {})}))
            run = subprocess.run([shadow, op, scope, delivery], capture_output=True, text=True, timeout=25,
                                 env=dict(self.host_env, PM_SHADOW_TOKEN="Ada-" + secret))
            if denied:
                assert run.returncode != 0
                return None
            assert run.returncode == 0, run.stderr
            return json.loads(run.stdout)

        first = call("dispatch")
        req = first["request"]
        assert first["status"] == "enqueued" and len(req) == 11
        assert call("dispatch")["status"] == "replayed"
        assert call("receipt")["state"] == "queued"
        if self.lane == "AXIOMS" and before["kind"] == self.kind:
            # Stale execution cannot complete after lease expiry and replacement.
            claim = self.request("claim", {}, worker=True)
            first_lease = claim["lease"]
            time.sleep(5.2)
            second = self.request("claim", {}, worker=True)["lease"]
            assert second["epoch"] > first_lease["epoch"] and second["attempt"] == 2

            def fault(lease):
                fields = {k: lease[k] for k in ("lease_id", "worker_id", "epoch", "attempt")}
                return dict(req, **fields, outcome="infra_fault", failure_class="timeout", trusted=False)

            self.request("complete", fault(first_lease), worker=True, expected=409)
            assert self.request("complete", fault(second), worker=True)["status"] == "requeued"
            assert call("receipt")["state"] == "queued"
        self.once()
        ref = dict(request=req, outcome="passed")
        result = call("receipt", {"reference": ref})
        assert result["comparison"] == "agrees" and result["outcome"] == "passed", result
        assert result["verification_status"] == "unverified"
        assert result["primary_status"] == before["verification_status"]
        assert call("receipt", {"reference": dict(ref, outcome="failed")})["comparison"] == "differs"
        call("receipt", {"reference": dict(ref, request=dict(req, content_sha256="0" * 64))}, denied=True)
        view = self.request("status", {"request_id": req["request_id"]})
        receipt = json.loads(view["signed"]["payload"])
        self.request("complete", receipt, worker=True)
        assert call("receipt", {"reference": ref}) == result
        assert before == api("Plan", "GET", path)
        print(self.lane, "signed shadow comparison, replay and binding checks passed", flush=True)


def main(args):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        dsn = docker_postgres(stack)
        subprocess.run([args.host, "--migrate"], check=True, env={"PROOFMESH_DATABASE_URL": dsn})
        secret = secrets.token_hex(24)
        queues = {name: Queue(stack, root, args, name) for name in LANES}
        opts = {"PM_VERIFY_DELIVERY_LANES": ",".join(LANES)}
        for q in queues.values():
            opts.update(q.host_options())
        proc, base = start_pm_host(host_bin=args.host, dsn=dsn, routes="health,runtime,projects,live",
                                   secret=secret, verifier_env=opts)
        stack.callback(stop_proc, proc)
        db = stack.enter_context(psycopg.connect(dsn, autocommit=True))
        db.execute("SET default_transaction_read_only=on")

        def api(*params):
            return http_call(base, secret, *params)

        def record(delivery):
            return db.execute(
                "SELECT dispatch_state,verification_status,outcome,receipt_json,verifier_request_id "
                "FROM pm_delivery_verifications WHERE delivery_id=%s", (delivery,)
            ).fetchone()

        fixture = REPO / "rust/crates/pm-host/tests/fixtures/bench-lean4.json"
        original = json.loads(fixture.read_text(encoding="utf-8"))
        assert MANIFEST["version"] != original["version"]
        for project in ["alpha", "beta"]:
            api("Plan", "POST", "", dict(project_id=project, title=project, members=["Ada"]))
            path = f"/{project}/benches/lean4-proof"
            api("Plan", "PUT", path, dict(enabled=True, expected_revision=0, manifest=original))
            # The opt-in profile must not overwrite the pinned manifest in place.
            api("Plan", "PUT", path, dict(enabled=True, expected_revision=1,
                                         manifest=dict(MANIFEST, version=original["version"])), 409)
            api("Plan", "PUT", path, dict(enabled=True, expected_revision=1, manifest=MANIFEST))
        foreign = [queues[lane].submit(api, "beta") for lane in ["AXIOMS", "L1", "BUILD_L2"]]
        paused = queues["L2"]
        stop_proc(paused.proc)
        manual = paused.submit(api, suffix="-manual")
        assert api("Plan", "POST", f"/alpha/deliveries/{manual}/review",
                   dict(version=1, decision="accepted", note="synthetic manual review"))["review_status"] == "accepted"
        deliveries = {name: q.submit(api) for name, q in queues.items()}

        for name in ["L1", "AXIOMS", "CERTIFICATE", "BUILD_L1", "BUILD_L2", "L2"]:
            q = queues[name]
            delivery = deliveries[name]
            if name == "L2":
                assert record(delivery)[0] == "pending_dispatch"
                assert record(manual)[:2] == ("pending_dispatch", "unverified")
                q.start(stack)
            # Both L2 deliveries must be dispatched once the lane recovers.
            # Either can be claimed first. Check each receipt against its own
            # request and preserve the independent manual review decision.
            expected = {delivery: "pending"}
            if name == "L2":
                expected[manual] = "accepted"
            for item in expected:
                wait_until(lambda: record(item)[0] != "pending_dispatch", name + " dispatch")
                assert record(item)[0] == "dispatched", (name, record(item))
            assert len({record(item)[4] for item in expected}) == len(expected)
            for _ in expected:
                q.once()
            for item, review in expected.items():
                wait_until(lambda: record(item)[0] != "dispatched", name + " reconciliation")
                state, verification, outcome, receipt, request_id = record(item)
                assert (state, outcome) == ("completed", "passed"), (name, state, outcome)
                assert receipt["request_id"] == request_id and receipt["environment_id"] == q.environment
                assert receipt["worker_id"] == q.base["PM_VERIFY_WORKER_ID"] and receipt["trusted"]
                assert verification == ("verified" if name == "L1" else "unverified")
                assert api("Plan", "GET", "/alpha/deliveries/" + item)["review_status"] == review
                print(name, "automatic receipt", outcome, verification, review, flush=True)
        for name, q in queues.items():
            q.compare(args.host.with_name("verifier-shadow"), base, secret, deliveries[name], api)
        # Use the original L1 delivery as a second, independent shadow input.
        primary = record(deliveries["L1"])
        for lane in ["AXIOMS", "L2", "CERTIFICATE"]:
            queues[lane].compare(args.host.with_name("verifier-shadow"), base, secret, deliveries["L1"], api)
            assert record(deliveries["L1"]) == primary
        print("OK: extra shadow lanes leave the original L1 receipt unchanged")
        assert all(record(item)[:3] == ("pending_dispatch", "unverified", None) for item in foreign)
        origin = base.removesuffix("/api/v4/projects")

        def read_pool():
            query = Request(origin + "/api/verifiers", headers={"Authorization": "Bearer Ada-" + secret})
            with urlopen(query, timeout=10) as response:
                assert response.headers.get("Cache-Control") == "private, no-cache"
                return json.load(response)

        # A real certificate check can outlast the online window of idle --service-once workers.
        for q in queues.values():
            q.once()
        wait_for_pool(read_pool, check_capacity=args.check_capacity)
        if args.check_capacity:
            print("OK: all six capacities report one independent free slot")
        assert api("Plan", "GET", f"/alpha/deliveries/{manual}")["review_status"] == "accepted"
        print("OK: six queues, project isolation, host collaboration during outage, independent review")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    for flag in ("--host", "--verifier", "--lean"):
        parser.add_argument(flag, required=True, type=lambda value: Path(value).resolve(strict=True))
    for flag in ("--toolkit-bin", "--toolkit-repo", "--certificate-workspace"):
        parser.add_argument(flag, type=lambda value: Path(value).resolve(strict=True))
    parser.add_argument("--check-capacity", action="store_true", help="also assert the per-kind projection from #1102")
    options = parser.parse_args()
    if bool(options.toolkit_bin) != bool(options.toolkit_repo):
        parser.error("--toolkit-bin and --toolkit-repo must be specified together")
    main(options)
