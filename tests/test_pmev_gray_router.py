"""Unit and HTTP integration tests for `deploy/production/pmev_gray_router.py`.

Compatible with both `pytest -q` and stdlib `python3 -m unittest` so pre-release
verification works identically in Python-minimal staging containers.
"""

from __future__ import annotations

import dataclasses
import hashlib
import importlib.util
import json
import multiprocessing
import pathlib
import sqlite3
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from unittest.mock import Mock, patch

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
ROUTER_PATH = REPO_ROOT / "deploy" / "production" / "pmev_gray_router.py"

_SPEC = importlib.util.spec_from_file_location("pmev_gray_router", ROUTER_PATH)
assert _SPEC is not None and _SPEC.loader is not None
router_mod = importlib.util.module_from_spec(_SPEC)
sys.modules["pmev_gray_router"] = router_mod
_SPEC.loader.exec_module(router_mod)

_ROLLOUT = importlib.util.spec_from_file_location(
    "pmev_rollout", ROUTER_PATH.with_name("pmev_rollout.py")
)
assert _ROLLOUT is not None and _ROLLOUT.loader is not None
rollout_mod = importlib.util.module_from_spec(_ROLLOUT)
_ROLLOUT.loader.exec_module(rollout_mod)

LEAN = "/v1/enqueue-lean"
DAG = "/v1/enqueue-dag"
STATUS = "/v1/status"
PMEV = {"X-ProofMesh-Verifier-Channel": "pmev"}
RESUME = {"X-ProofMesh-Verifier-Resume": "primary"}
DRAFT = "lean4:l1-draft"


def _serve(server: ThreadingHTTPServer) -> threading.Thread:
    thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
    thread.start()
    return thread


class MockVerifierServer:
    """In-memory mock verifier capturing requests for PRIMARY, BETA, or BETA_DAG."""

    def __init__(self, label: str) -> None:
        self.label = label
        self.requests: list[dict[str, Any]] = []
        self.fail_status: int | None = None
        self.fail_error: str | None = None
        self.content_type: str | None = "application/json"
        self.stall_enqueue: threading.Event | None = None
        self._lock = threading.Lock()

        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b""
                parsed = json.loads(raw.decode("utf-8")) if raw else {}
                with outer._lock:
                    outer.requests.append(
                        {
                            "path": self.path,
                            "auth": self.headers.get("Authorization"),
                            "channel": self.headers.get("X-ProofMesh-Verifier-Channel"),
                            "resume": self.headers.get("X-ProofMesh-Verifier-Resume"),
                            "body": parsed,
                            "raw_len": len(raw),
                        }
                    )
                    forced = outer.fail_status
                    stall = outer.stall_enqueue

                if stall is not None and self.path.startswith("/v1/enqueue"):
                    # Consume the whole request, then withhold its acknowledgement.
                    stall.wait(timeout=5)
                    return

                if forced is not None:
                    error = outer.fail_error or f"{outer.label}_forced_{forced}"
                    self._reply(forced, {"error": error})
                    return

                if self.path in ("/v1/enqueue-lean", "/v1/enqueue-dag", "/v1/enqueue"):
                    req_id = parsed.get("request", {}).get("request_id") or parsed.get("request_id")
                    self._reply(
                        200,
                        {
                            "status": "enqueued",
                            "request_id": req_id,
                            "handled_by": outer.label,
                        },
                    )
                    return

                if self.path == "/v1/status":
                    req_id = parsed.get("request_id")
                    self._reply(
                        200,
                        {
                            "request_id": req_id,
                            "state": "queued",
                            "handled_by": outer.label,
                        },
                        extra_headers={"x-pm-signature-kid": f"kid-{outer.label}"},
                    )
                    return

                self._reply(404, {"error": "not_found"})

            def _reply(
                self,
                status: int,
                payload: dict[str, Any],
                extra_headers: dict[str, str] | None = None,
            ) -> None:
                data = json.dumps(payload, separators=(",", ":")).encode("utf-8")
                self.send_response(status)
                if outer.content_type is not None:
                    self.send_header("Content-Type", outer.content_type)
                self.send_header("Content-Length", str(len(data)))
                if extra_headers:
                    for k, v in extra_headers.items():
                        self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = _serve(self._server)

    @property
    def url(self) -> str:
        host, port = self._server.server_address[:2]
        return f"http://{host}:{port}"

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=3.0)


def _http_post(
    url: str,
    payload: bytes,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, Any], dict[str, str]]:
    hdrs = {"Content-Type": "application/json"}
    if headers:
        hdrs.update(headers)
    req = urllib.request.Request(url, data=payload, headers=hdrs, method="POST")
    try:
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=10.0) as resp:
            body = json.loads(resp.read().decode("utf-8"))
            return resp.status, body, {k.lower(): v for k, v in resp.headers.items()}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8")
        body = json.loads(raw) if raw else {}
        hdr_map = {k.lower(): v for k, v in exc.headers.items()} if exc.headers else {}
        return exc.code, body, hdr_map


def _sample_lean_body(
    request_id: str, capability: str = "lean4:l1", source: str = "theorem t : True := trivial\n"
) -> bytes:
    return json.dumps(
        {
            "request": {
                "schema_version": 1,
                "request_id": request_id,
                "project_id": "task-1",
                "bench_id": "lean4-proof",
                "manifest_version": "1",
                "work_id": "node-1",
                "work_version": 1,
                "delivery_id": "vj_00000000000000000000000000000001",
                "capability": capability,
                "environment_id": "lean436",
                "content_sha256": hashlib.sha256(source.encode()).hexdigest(),
            },
            "source": source,
            "signatures": ["theorem t : True"],
        },
        ensure_ascii=False,
    ).encode("utf-8")


def _approval_body(request_id: str, path: str = LEAN, capability: str = "lean4:l1") -> bytes:
    payload = json.loads(_sample_lean_body(request_id, capability))
    payload["request"]["delivery_id"] = request_id
    return json.dumps(payload["request"] if path == "/v1/enqueue" else payload).encode()


def _sample_dag_body(request_id: str) -> bytes:
    return json.dumps(
        {
            "request": {
                "schema_version": 1,
                "request_id": request_id,
                "project_id": "task-1",
                "bench_id": "lean4-proof",
                "manifest_version": "1",
                "work_id": "node-1",
                "work_version": 1,
                "delivery_id": "vj_00000000000000000000000000000002",
                "capability": "lean4:dag-l2",
                "environment_id": "lean436",
                "content_sha256": "b" * 64,
            },
            "manifest": '{"schema_version":1,"root":"PmSeal.Anchor","modules":[]}',
            "sources": {},
        }
    ).encode("utf-8")


class PmevGrayRouterTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.db_path = str(pathlib.Path(self.tmpdir.name) / "routes.sqlite3")
        self.primary = MockVerifierServer("primary")
        self.beta = MockVerifierServer("beta_lean")
        self.beta_dag = MockVerifierServer("beta_dag")

        self.config = router_mod.RouterConfig(
            bind_host="127.0.0.1",
            bind_port=0,
            db_path=self.db_path,
            primary_url=self.primary.url,
            beta_url=self.beta.url,
            beta_dag_url=self.beta_dag.url,
            inbound_submit_token="router-inbound-token-0123456789abcdef",
            primary_submit_token="primary-token-0123456789abcdef012345",
            beta_submit_token="beta-lean-token-0123456789abcdef0123",
            beta_dag_submit_token="beta-dag-token-0123456789abcdef01234",
            max_body_bytes=router_mod.MAX_BODY_BYTES,
            forward_timeout_secs=5.0,
        )
        self.store = router_mod.RouteStore(self.db_path)
        self.app = router_mod.PmevGrayRouterApp(self.config, self.store)
        self.http_server = router_mod.PmevGrayHTTPServer(("127.0.0.1", 0), self.app)
        self.http_thread = _serve(self.http_server)
        host, port = self.http_server.server_address[:2]
        self.router_url = f"http://{host}:{port}"
        self.auth_hdr = {"Authorization": f"Bearer {self.config.inbound_submit_token}"}

    def tearDown(self) -> None:
        self.http_server.shutdown()
        self.http_server.server_close()
        self.http_thread.join(timeout=3.0)
        self.store.close()
        self.primary.close()
        self.beta.close()
        self.beta_dag.close()
        self.tmpdir.cleanup()

    def test_constants_match_grayscale_contract(self) -> None:
        self.assertEqual(router_mod.MAX_BODY_BYTES, 28 * 1024 * 1024)
        self.assertEqual(router_mod.FORWARD_TIMEOUT_SECS, 45.0)

    def test_legacy_sqlite_table_without_backend_column_migrates_cleanly(self) -> None:
        legacy_db = str(pathlib.Path(self.tmpdir.name) / "legacy.sqlite3")
        conn = sqlite3.connect(legacy_db)
        conn.execute(
            "CREATE TABLE beta_routes (request_id TEXT PRIMARY KEY, created_at REAL NOT NULL)"
        )
        conn.execute("INSERT INTO beta_routes (request_id, created_at) VALUES ('req-old', 123.0)")
        conn.commit()
        conn.close()

        migrated = router_mod.RouteStore(legacy_db)
        try:
            self.assertEqual(migrated.lookup("req-old"), router_mod.BACKEND_BETA_LEAN)
            migrated.record("req-dag", router_mod.BACKEND_BETA_DAG)
            self.assertEqual(migrated.lookup("req-dag"), router_mod.BACKEND_BETA_DAG)
        finally:
            migrated.close()

    def test_rule1_enqueue_dag_routes_to_beta_dag_and_status_follows(self) -> None:
        status, body, _ = _http_post(
            f"{self.router_url}/v1/enqueue-dag",
            _sample_dag_body("pmjob-dag-001"),
            headers=self.auth_hdr,
        )
        self.assertEqual(status, 200)
        self.assertEqual(body["handled_by"], "beta_dag")
        self.assertEqual(len(self.beta_dag.requests), 1)
        self.assertEqual(
            self.beta_dag.requests[0]["auth"],
            f"Bearer {self.config.beta_dag_submit_token}",
        )
        self.assertEqual(len(self.primary.requests), 0)
        self.assertEqual(len(self.beta.requests), 0)
        self.assertEqual(self.store.lookup("pmjob-dag-001"), "beta_dag")

        st_code, st_body, st_hdrs = _http_post(
            f"{self.router_url}/v1/status",
            json.dumps({"request_id": "pmjob-dag-001"}).encode("utf-8"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st_code, 200)
        self.assertEqual(st_body["handled_by"], "beta_dag")
        self.assertEqual(st_hdrs.get("x-pm-signature-kid"), "kid-beta_dag")

    def test_rule2_pmev_header_forces_beta_lean_and_never_falls_back_to_primary(self) -> None:
        hdrs = {**self.auth_hdr, "X-ProofMesh-Verifier-Channel": "pmev"}
        large_6m_source = "-- " + ("x" * (6 * 1024 * 1024)) + "\ntheorem t : True := trivial\n"
        status, body, _ = _http_post(
            f"{self.router_url}/v1/enqueue-lean",
            _sample_lean_body("pmjob-pmev-large-1", "lean4:l1", source=large_6m_source),
            headers=hdrs,
        )
        self.assertEqual(status, 200)
        self.assertEqual(body["handled_by"], "beta_lean")
        self.assertEqual(len(self.primary.requests), 0)
        self.assertEqual(self.store.lookup("pmjob-pmev-large-1"), "beta_lean")

        # Shut down BETA_URL completely: explicit `pmev` channel MUST return 503
        # `pmev_grayscale_unavailable` and NEVER leak the 6 MiB payload to PRIMARY_URL.
        self.beta.close()
        status_down, body_down, _ = _http_post(
            f"{self.router_url}/v1/enqueue-lean",
            _sample_lean_body("pmjob-pmev-large-2", "lean4:l1", source=large_6m_source),
            headers=hdrs,
        )
        self.assertEqual(status_down, 503)
        self.assertEqual(body_down["error"], "pmev_grayscale_unavailable")
        self.assertIs(body_down["uncommitted"], True)
        self.assertEqual(self.store.lookup("pmjob-pmev-large-2"), "beta_lean")
        self.assertEqual(len(self.primary.requests), 0)

    def test_dag_generic_503_is_ambiguous_but_connection_refusal_is_definitive(self) -> None:
        self.beta_dag.fail_status = 503
        st_busy, b_busy, _ = _http_post(
            f"{self.router_url}/v1/enqueue-dag",
            _sample_dag_body("pmjob-dag-busy-503"),
            headers=self.auth_hdr,
        )
        self.beta_dag.fail_status = None
        self.assertEqual(st_busy, 503)
        self.assertEqual(b_busy["error"], "pmev_grayscale_unavailable")
        self.assertIs(b_busy["uncommitted"], False)
        self.assertEqual(self.store.lookup("pmjob-dag-busy-503"), "beta_dag")

        self.beta_dag.close()
        st_conn, b_conn, _ = _http_post(
            f"{self.router_url}/v1/enqueue-dag",
            _sample_dag_body("pmjob-dag-conn-refused"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st_conn, 503)
        self.assertEqual(b_conn["error"], "pmev_grayscale_unavailable")
        self.assertIs(b_conn["uncommitted"], True)
        self.assertEqual(self.store.lookup("pmjob-dag-conn-refused"), "beta_dag")
        self.assertEqual(self.primary.requests, [])
        self.assertEqual(self.beta.requests, [])

    def test_read_timeout_then_delayed_visibility_only_polls_original_backend(self) -> None:
        config = dataclasses.replace(self.config, forward_timeout_secs=0.4)
        app = router_mod.PmevGrayRouterApp(config, self.store, admit_draft=lambda _: True)
        for path, backend, req_id, payload in (
            (DAG, self.beta_dag, "dag", _sample_dag_body("dag")),
            (LEAN, self.beta, "draft", _sample_lean_body("draft", DRAFT)),
        ):
            with self.subTest(backend=backend.label):
                release = threading.Event()
                backend.stall_enqueue = release
                try:
                    reply = app.handle("POST", path, self.auth_hdr, payload)
                    self.assertEqual(reply.status, 503)
                    self.assertIs(json.loads(reply.body)["uncommitted"], False)
                    self.assertEqual(self.store.lookup(req_id), backend.label)
                    self.assertEqual([r["path"] for r in backend.requests], [path])

                    # While the first enqueue is still running, a second dispatcher
                    # can see a temporary 404. Neither path may cause a second send.
                    poll = json.dumps({"request_id": req_id}).encode()
                    backend.fail_status = 404
                    for endpoint, body in ((STATUS, poll), (path, payload)):
                        pending = app.handle("POST", endpoint, self.auth_hdr, body)
                        self.assertEqual(pending.status, 503)
                        self.assertIs(json.loads(pending.body)["uncommitted"], False)
                finally:
                    backend.fail_status = None
                    release.set()

                found = app.handle("POST", STATUS, self.auth_hdr, poll)
                self.assertEqual(found.status, 200)
                self.assertEqual(json.loads(found.body)["handled_by"], backend.label)
                self.assertEqual(found.extra_headers["x-pm-signature-kid"], f"kid-{backend.label}")
                self.assertEqual([r["path"] for r in backend.requests], [path, STATUS, STATUS])
                self.assertEqual(self.primary.requests, [])

    def test_default_draft_and_formal_use_primary_even_with_healthy_beta(self) -> None:
        for req_id, capability in (("formal", "lean4:l1"), ("draft", DRAFT)):
            with self.subTest(request_id=req_id):
                status, body, _ = _http_post(
                    self.router_url + LEAN, _sample_lean_body(req_id, capability), self.auth_hdr
                )
                self.assertEqual(status, 200)
                self.assertEqual(body["handled_by"], "primary")
                self.assertEqual(self.store.lookup(req_id), "primary")
                status, body, _ = _http_post(
                    self.router_url + STATUS, json.dumps({"request_id": req_id}).encode(), self.auth_hdr
                )
                self.assertEqual(status, 200)
                self.assertEqual(body["handled_by"], "primary")
        self.assertEqual([r["path"] for r in self.primary.requests], [LEAN, STATUS, LEAN, STATUS])
        self.assertEqual(self.beta.requests, [])
        self.assertEqual(self.beta_dag.requests, [])

    def test_only_unsent_admitted_draft_falls_back_and_stays_primary(self) -> None:
        app = router_mod.PmevGrayRouterApp(self.config, self.store, admit_draft=lambda _: True)
        payload = _sample_lean_body("fallback", DRAFT)
        self.beta.close()
        with patch.object(router_mod, "forward_http", wraps=router_mod.forward_http) as forward:
            reply = app.handle("POST", LEAN, self.auth_hdr, payload)
        self.assertEqual(
            [call.kwargs["url"] for call in forward.call_args_list],
            [self.beta.url + LEAN, self.primary.url + LEAN],
        )
        self.assertEqual(reply.status, 200)
        self.assertEqual(json.loads(reply.body)["handled_by"], "primary")
        self.assertEqual(self.store.lookup("fallback"), "primary")
        self.assertEqual(self.primary.requests[0]["auth"], f"Bearer {self.config.primary_submit_token}")
        self.assertIsNone(self.primary.requests[0]["channel"])
        replay = app.handle("POST", LEAN, self.auth_hdr, payload)
        self.assertEqual(json.loads(replay.body)["status"], "replayed")
        poll = app.handle("POST", STATUS, self.auth_hdr, b'{"request_id":"fallback"}')
        self.assertEqual(json.loads(poll.body)["handled_by"], "primary")
        self.assertEqual([r["path"] for r in self.primary.requests], [LEAN, STATUS])

    def test_http_capacity_refusal_requires_native_content_type_for_transfer(self) -> None:
        app = router_mod.PmevGrayRouterApp(self.config, self.store, admit_draft=lambda _: True)
        self.beta.fail_status = 503
        self.beta.fail_error = "queue_capacity_exceeded"
        types = (None, "text/plain", "application/json; charset=utf-8", "application/json")
        for index, content_type in enumerate(types):
            with self.subTest(content_type=content_type):
                self.beta.content_type = content_type
                req_id = f"capacity-{index}"
                payload = _sample_lean_body(req_id, DRAFT)
                reply = app.handle("POST", LEAN, self.auth_hdr, payload)
                if content_type == "application/json":
                    self.assertEqual(reply.status, 200)
                    self.assertEqual(self.store.lookup(req_id), "primary")
                else:
                    self.assertEqual(reply.status, 503)
                    self.assertIs(json.loads(reply.body)["uncommitted"], False)
                    self.assertEqual(self.store.lookup(req_id), "beta_lean")
        self.assertEqual([r["path"] for r in self.primary.requests], [LEAN])
        self.assertEqual(self.primary.requests[0]["body"]["request"]["request_id"], "capacity-3")

    def test_http_resume_header_only_controls_primary_retry(self) -> None:
        req_id = "pmreplan-" + "a" * 64 + "-0"
        payload = _approval_body(req_id)
        headers = {**self.auth_hdr, "x-proofmesh-verifier-resume": "primary"}
        refused = router_mod.UpstreamUnreachableError("offline", uncommitted=True)
        with patch.object(router_mod, "forward_http", side_effect=refused):
            status, body, _ = _http_post(self.router_url + LEAN, payload, headers)
        self.assertEqual(status, 503)
        self.assertIs(body["uncommitted"], False)
        query = json.dumps({"request_id": req_id}).encode()
        status, _, _ = _http_post(self.router_url + STATUS, query, self.auth_hdr)
        self.assertEqual(status, 404)
        status, body, _ = _http_post(self.router_url + LEAN, payload, headers)
        self.assertEqual(status, 200)
        self.assertEqual(body["handled_by"], "primary")
        self.assertEqual([r["path"] for r in self.primary.requests], [LEAN])
        self.assertIsNone(self.primary.requests[0]["resume"])
        self.assertEqual(self.beta.requests, [])
        self.assertEqual(self.beta_dag.requests, [])

    def test_body_limit_28mib_returns_413_and_unauthorized_returns_401(self) -> None:
        st_unauth, b_unauth, _ = _http_post(
            f"{self.router_url}/v1/status",
            b'{"request_id":"x"}',
            headers={"Authorization": "Bearer wrong-token"},
        )
        self.assertEqual(st_unauth, 401)
        self.assertEqual(b_unauth["error"], "unauthorized")

        # Use a tiny capped app config to verify HTTP 413 enforcement over real sockets.
        small_cfg = router_mod.RouterConfig(
            bind_host="127.0.0.1",
            bind_port=0,
            db_path=":memory:",
            primary_url=self.primary.url,
            beta_url=self.beta.url,
            beta_dag_url=self.beta_dag.url,
            max_body_bytes=1024,
        )
        small_store = router_mod.RouteStore(":memory:")
        small_srv = router_mod.PmevGrayHTTPServer(
            ("127.0.0.1", 0),
            router_mod.PmevGrayRouterApp(small_cfg, small_store),
        )
        t = _serve(small_srv)
        try:
            host, port = small_srv.server_address[:2]
            st_413, b_413, _ = _http_post(
                f"http://{host}:{port}/v1/enqueue-lean",
                b"x" * 2048,
            )
            self.assertEqual(st_413, 413)
            self.assertEqual(b_413["error"], "payload_too_large")
        finally:
            small_srv.shutdown()
            small_srv.server_close()
            t.join(timeout=3.0)
            small_store.close()


class RouteOwnershipTests(unittest.TestCase):
    """Exercise the on-disk journal with deterministic transport failures."""

    def setUp(self) -> None:
        directory = self.enterContext(tempfile.TemporaryDirectory())
        # No deployment environment or external HTTP is needed for this suite.
        with patch.object(router_mod.os, "environ", {}):
            config = router_mod.RouterConfig.from_env()
        self.config = dataclasses.replace(
            config,
            db_path=str(pathlib.Path(directory) / "routes.db"),
            primary_url="http://primary.invalid",
            beta_url="http://beta.invalid",
            beta_dag_url="http://dag.invalid",
        )
        self.store = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(lambda: self.store.close())
        self.admit = Mock(return_value=True)
        self.app = router_mod.PmevGrayRouterApp(self.config, self.store, admit_draft=self.admit)
        self.forward = self.enterContext(patch.object(router_mod, "forward_http"))

    def restart_at_zero(self) -> None:
        self.store.close()
        self.store = router_mod.RouteStore(self.config.db_path)
        self.app = router_mod.PmevGrayRouterApp(self.config, self.store)

    @staticmethod
    def accepted(req_id: str, status: str = "enqueued") -> Any:
        data = json.dumps({"request_id": req_id, "status": status}).encode()
        return router_mod.UpstreamReply(200, data)

    def poll(self, req_id: str) -> Any:
        return self.app.handle("POST", STATUS, {}, json.dumps({"request_id": req_id}).encode())

    def urls(self) -> list[str]:
        return [call.kwargs["url"] for call in self.forward.call_args_list]

    def assert_unavailable(self, reply: Any, *, unsent: bool = False) -> None:
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], unsent)

    def test_unconfigured_restart_keeps_old_owner_and_sends_new_drafts_to_primary(self) -> None:
        self.forward.return_value = self.accepted("old")
        old = _sample_lean_body("old", DRAFT)
        self.assertEqual(self.app.handle("POST", LEAN, {}, old).status, 200)
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN])
        self.forward.reset_mock()

        for batch in range(2):
            self.restart_at_zero()
            for index in range(21):
                req_id = f"new-{batch}-{index}"
                self.forward.return_value = self.accepted(req_id)
                payload = _sample_lean_body(req_id, DRAFT)
                self.assertEqual(self.app.handle("POST", LEAN, {}, payload).status, 200)
                self.assertEqual(self.store.lookup(req_id), "primary")
        self.assertEqual(self.urls(), [self.config.primary_url + LEAN] * 42)
        # The transport would fail if an accepted request were sent a second time.
        self.forward.side_effect = router_mod.UpstreamUnreachableError("lost reply", uncommitted=False)
        replay = self.app.handle("POST", LEAN, {}, old)
        self.assertEqual(replay.status, 200)
        self.assertEqual(json.loads(replay.body), {"request_id": "old", "status": "replayed"})
        self.assertEqual(self.forward.call_count, 42)
        self.assert_unavailable(self.poll("old"))
        self.assertEqual(self.urls()[-1], self.config.beta_url + STATUS)

    def test_lost_reply_survives_restart_and_failed_status_connect(self) -> None:
        body = _sample_lean_body("lost", DRAFT)
        self.forward.side_effect = router_mod.UpstreamUnreachableError("lost", uncommitted=False)
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.restart_at_zero()
        self.forward.side_effect = router_mod.UpstreamUnreachableError("offline", uncommitted=True)
        self.assert_unavailable(self.poll("lost"))
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.assertEqual(self.store.lookup("lost"), "beta_lean")
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN, self.config.beta_url + STATUS])

    def test_lost_primary_reply_after_transfer_never_reopens_beta(self) -> None:
        body = _sample_lean_body("transferred", DRAFT)
        self.forward.side_effect = [
            router_mod.UpstreamUnreachableError("refused", uncommitted=True),
            router_mod.UpstreamUnreachableError("lost", uncommitted=False),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
        ]
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.assert_unavailable(self.poll("transferred"))
        self.assertEqual(self.store.lookup("transferred"), "primary")
        self.assertEqual(
            self.urls(),
            [
                self.config.beta_url + LEAN,
                self.config.primary_url + LEAN,
                self.config.primary_url + STATUS,
            ],
        )
        self.admit.assert_called_once()

    @staticmethod
    def pmev_capacity_refusal() -> Any:
        return router_mod.UpstreamReply(503, b'{"error":"queue_capacity_exceeded"}', "application/json")

    def test_pmev_capacity_refusal_of_explicit_lean_or_dag_never_changes_backend(self) -> None:
        for req_id, path, payload, url in (
            ("lean", LEAN, _sample_lean_body("lean", DRAFT), self.config.beta_url),
            ("dag", DAG, _sample_dag_body("dag"), self.config.beta_dag_url),
        ):
            with self.subTest(path=path):
                self.forward.reset_mock()
                self.forward.return_value = self.pmev_capacity_refusal()
                first = self.app.handle("POST", path, PMEV, payload)
                self.restart_at_zero()
                for reply in (first, self.app.handle("POST", path, PMEV, payload), self.poll(req_id)):
                    self.assert_unavailable(reply, unsent=True)
                    self.assertEqual(json.loads(reply.body)["request_id"], req_id)
                    self.assertEqual(json.loads(reply.body)["error"], "pmev_grayscale_unavailable")
                self.assertEqual(self.urls(), [url + path])

    def test_pmev_capacity_refusal_of_admitted_draft_allows_one_primary_transfer(self) -> None:
        payload = _sample_lean_body("transfer", DRAFT)
        self.forward.side_effect = [self.pmev_capacity_refusal(), self.accepted("transfer")]
        self.assertEqual(self.app.handle("POST", LEAN, {}, payload).status, 200)
        self.restart_at_zero()
        self.assertEqual(self.store.lookup("transfer"), "primary")
        replay = self.app.handle("POST", LEAN, {}, payload)
        self.assertEqual(json.loads(replay.body)["status"], "replayed")
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN, self.config.primary_url + LEAN])

    def test_pmev_capacity_error_on_primary_or_status_cannot_authorize_transfer(self) -> None:
        self.forward.side_effect = [
            self.pmev_capacity_refusal(),
            self.accepted("beta-accepted"),
            self.pmev_capacity_refusal(),
        ]
        self.admit.return_value = False
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, _sample_lean_body("old", DRAFT)))
        payload = _sample_lean_body("beta-accepted", DRAFT)
        self.assertEqual(self.app.handle("POST", LEAN, PMEV, payload).status, 200)
        self.assert_unavailable(self.poll("beta-accepted"))
        self.assertEqual(self.store.lookup("beta-accepted"), "beta_lean")
        self.assertEqual(
            self.urls(),
            [self.config.primary_url + LEAN, self.config.beta_url + LEAN, self.config.beta_url + STATUS],
        )

    def test_primary_draft_capacity_refusal_is_durable_and_bound_to_the_id(self) -> None:
        self.restart_at_zero()
        self.forward.return_value = router_mod.UpstreamReply(
            429, b'{"error":"draft_queue_capacity_exceeded"}'
        )
        body = _sample_lean_body("full", DRAFT)
        first = self.app.handle("POST", LEAN, {}, body)
        self.restart_at_zero()
        for reply in (first, self.app.handle("POST", LEAN, {}, body), self.poll("full")):
            self.assert_unavailable(reply, unsent=True)
            self.assertEqual(json.loads(reply.body)["request_id"], "full")
            self.assertEqual(json.loads(reply.body)["error"], "upstream_unavailable")
        self.assertEqual(self.urls(), [self.config.primary_url + LEAN])

    def test_capacity_error_from_wrong_center_or_with_extra_fields_is_ambiguous(self) -> None:
        for req_id, admit, response in (
            ("beta-full", True, b'{"error":"draft_queue_capacity_exceeded"}'),
            ("extra", False, b'{"error":"draft_queue_capacity_exceeded","extra":true}'),
        ):
            with self.subTest(req_id=req_id):
                self.admit.return_value = admit
                self.forward.reset_mock()
                self.forward.return_value = router_mod.UpstreamReply(429, response)
                body = _sample_lean_body(req_id, DRAFT)
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
                url = self.config.beta_url if admit else self.config.primary_url
                self.assertEqual(self.urls(), [url + LEAN])

    def test_ambiguous_acknowledgements_cannot_authorize_fallback(self) -> None:
        cases = [
            (500, b"{}"),
            (502, b"{}"),
            (502, b'{"error":"queue_capacity_exceeded"}'),
            (503, b'{"error":"busy"}'),
            (503, b'{"error":"queue_busy"}'),
            (503, b'{"error": "queue_capacity_exceeded"}'),
            (503, b'{"error":"queue_capacity_exceeded","uncommitted":true}'),
            (503, b'{"error":"pmev_grayscale_unavailable","uncommitted":true}'),
            (504, b"{}"),
            (200, b"invalid JSON"),
            (200, b'{"request_id":"wrong","status":"enqueued"}'),
            (202, b'{"request_id":"wrong","status":"replayed"}'),
            (204, b""),
        ]
        for i, (code, response) in enumerate(cases):
            with self.subTest(code=code, body=response):
                req_id = f"ambiguous-{i}"
                body = _sample_lean_body(req_id, DRAFT)
                self.forward.reset_mock()
                self.forward.return_value = router_mod.UpstreamReply(code, response, "application/json")
                for _ in range(2):
                    self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
                self.assertEqual(self.store.lookup(req_id), "beta_lean")
                self.assertEqual(self.urls(), [self.config.beta_url + LEAN])

    def test_upstream_client_errors_do_not_release_ownership(self) -> None:
        for code in (400, 401, 404, 409, 413, 422, 429):
            with self.subTest(code=code):
                req_id = f"rejected-{code}"
                body = _sample_lean_body(req_id, DRAFT)
                self.forward.reset_mock()
                self.forward.return_value = router_mod.UpstreamReply(code, b'{"error":"rejected"}')
                self.assertEqual(self.app.handle("POST", LEAN, {}, body).status, code)
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
                self.assertEqual(self.urls(), [self.config.beta_url + LEAN])
                self.assertEqual(self.store.lookup(req_id), "beta_lean")

    def test_connection_refused_stays_definitive_across_restart_and_retries(self) -> None:
        self.forward.side_effect = router_mod.UpstreamUnreachableError("refused", uncommitted=True)
        cases = [
            ("draft", LEAN, {}, _sample_lean_body("draft", DRAFT), "primary"),
            ("explicit", LEAN, PMEV, _sample_lean_body("explicit", DRAFT), "beta_lean"),
            ("dag", DAG, {}, _sample_dag_body("dag"), "beta_dag"),
        ]
        for _, path, headers, payload, _ in cases:
            self.assert_unavailable(self.app.handle("POST", path, headers, payload), unsent=True)
        self.restart_at_zero()
        for req_id, path, headers, payload, owner in cases:
            with self.subTest(owner=owner):
                self.assertEqual(self.store.lookup(req_id), owner)
                for reply in (self.app.handle("POST", path, headers, payload), self.poll(req_id)):
                    self.assert_unavailable(reply, unsent=True)
                    self.assertEqual(json.loads(reply.body)["request_id"], req_id)
        self.assertEqual(
            self.urls(),
            [
                self.config.beta_url + LEAN,
                self.config.primary_url + LEAN,
                self.config.beta_url + LEAN,
                self.config.beta_dag_url + DAG,
            ],
        )

    def test_v4_delivery_can_retry_an_unsent_request_only_on_its_original_lane(self) -> None:
        for index, path in enumerate((LEAN, "/v1/enqueue", "/v1/enqueue-runner")):
            with self.subTest(path=path):
                req_id = f"v4-{index:048x}"
                payload = _sample_lean_body(req_id)
                if path == "/v1/enqueue":
                    payload = json.dumps(json.loads(payload)["request"]).encode()
                self.forward.reset_mock()
                self.forward.side_effect = [
                    router_mod.UpstreamUnreachableError("refused", uncommitted=True),
                    self.accepted(req_id),
                ]
                self.assert_unavailable(self.app.handle("POST", path, {}, payload))
                self.restart_at_zero()
                self.assert_unavailable(self.poll(req_id))
                conflict = self.app.handle("POST", LEAN, PMEV, _sample_lean_body(req_id))
                self.assertEqual(conflict.status, 409)
                self.assertEqual(self.urls(), [self.config.primary_url + path])
                retry = self.app.handle("POST", path, {}, payload)
                self.assertEqual(json.loads(retry.body)["status"], "enqueued")
                replay = self.app.handle("POST", path, {}, payload)
                self.assertEqual(json.loads(replay.body)["status"], "replayed")
                self.assertEqual(self.urls(), [self.config.primary_url + path] * 2)

    def test_v4_exemption_excludes_lost_replies_drafts_and_lookalike_ids(self) -> None:
        self.restart_at_zero()
        for req_id, capability, unsent in (
            ("v4-" + "a" * 48, "lean4:l1", False),
            ("v4-" + "b" * 48, DRAFT, True),
            ("v4-" + "c" * 47, "lean4:l1", True),
        ):
            with self.subTest(req_id=req_id):
                body = _sample_lean_body(req_id, capability)
                self.forward.reset_mock()
                self.forward.side_effect = router_mod.UpstreamUnreachableError(
                    "connection lost", uncommitted=unsent
                )
                for _ in range(2):
                    self.assert_unavailable(self.app.handle("POST", LEAN, {}, body), unsent=unsent)
                self.assertEqual(self.urls(), [self.config.primary_url + LEAN])

    def test_synchronous_primary_approval_can_resume_only_after_zero_bytes_sent(self) -> None:
        # These jobs probe status before submitting an attempt. A confirmed
        # outbound connect refusal must allow that same attempt to resume.
        for path, req_id, capability in (
            (LEAN, "pmreplan-" + "a" * 64 + "-0", "lean4:l1-glue"),
            ("/v1/enqueue", "pmreplan-" + "b" * 64 + "-7", "lean4:l1"),
            (LEAN, "merge-42-2-" + "c" * 32 + "-12", "lean4:l1"),
            (LEAN, "closure-3-" + "d" * 40 + "-1", "lean4:closure-v1"),
        ):
            with self.subTest(path=path, req_id=req_id):
                self.forward.reset_mock()
                payload = _approval_body(req_id, path, capability)
                self.forward.side_effect = [
                    router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
                    router_mod.UpstreamUnreachableError("refused", uncommitted=True),
                    self.accepted(req_id),
                    router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
                ]
                self.assertEqual(self.poll(req_id).status, 404)
                self.assert_unavailable(self.app.handle("POST", path, RESUME, payload))
                self.restart_at_zero()
                self.assertEqual(self.poll(req_id).status, 404)
                self.assertEqual(self.store.lookup(req_id), "primary")
                self.assertEqual(self.app.handle("POST", path, {}, payload).status, 409)
                changed = json.loads(payload)
                if path == "/v1/enqueue":
                    changed["work_version"] = 2
                else:
                    changed["source"] = "changed"
                conflict = self.app.handle("POST", path, RESUME, json.dumps(changed).encode())
                self.assertEqual(conflict.status, 409)
                sent = self.app.handle("POST", path, RESUME, payload)
                self.assertEqual(json.loads(sent.body)["status"], "enqueued")
                self.assert_unavailable(self.poll(req_id))
                replay = self.app.handle("POST", path, RESUME, payload)
                self.assertEqual(json.loads(replay.body)["status"], "replayed")
                paths = (STATUS, path, path, STATUS)
                self.assertEqual(self.urls(), [self.config.primary_url + p for p in paths])

    def test_synchronous_retry_claim_is_exclusive_before_acknowledgement(self) -> None:
        req_id = "pmreplan-" + "8" * 64 + "-2"
        payload = _approval_body(req_id)
        self.forward.side_effect = router_mod.UpstreamUnreachableError("refused", uncommitted=True)
        self.assert_unavailable(self.app.handle("POST", LEAN, RESUME, payload))
        other = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(other.close)
        peer = router_mod.PmevGrayRouterApp(self.config, other)

        def retry(**kwargs: Any) -> Any:
            # Interleave the peer after the second connect, before its acknowledgement.
            self.forward.side_effect = None
            self.forward.return_value = router_mod.UpstreamReply(404, b'{"error":"not_found"}')
            self.assert_unavailable(peer.handle("POST", LEAN, RESUME, payload))
            self.assert_unavailable(self.poll(req_id))
            return self.accepted(req_id)

        self.forward.side_effect = retry
        result = self.app.handle("POST", LEAN, RESUME, payload)
        self.assertEqual(result.status, 200)
        replay = peer.handle("POST", LEAN, RESUME, payload)
        self.assertEqual(json.loads(replay.body)["status"], "replayed")
        self.assertEqual(self.urls(), [self.config.primary_url + p for p in (LEAN, LEAN, STATUS)])

    def test_synchronous_approval_lost_reply_cannot_resume_after_404(self) -> None:
        req_id = "pmreplan-" + "e" * 64 + "-0"
        payload = _approval_body(req_id)
        self.forward.side_effect = [
            router_mod.UpstreamUnreachableError("lost reply", uncommitted=False),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
        ]
        self.assert_unavailable(self.app.handle("POST", LEAN, RESUME, payload))
        self.restart_at_zero()
        self.assert_unavailable(self.poll(req_id))
        self.assert_unavailable(self.app.handle("POST", LEAN, RESUME, payload))
        self.assertEqual(self.urls(), [self.config.primary_url + LEAN, self.config.primary_url + STATUS])

    def test_async_replan_id_cannot_be_upgraded_to_a_synchronous_retry(self) -> None:
        req_id = "pmreplan-" + "f" * 64 + "-0"
        payload = _approval_body(req_id)
        self.forward.side_effect = router_mod.UpstreamUnreachableError("refused", uncommitted=True)
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, payload), unsent=True)
        self.assertEqual(self.app.handle("POST", LEAN, RESUME, payload).status, 409)
        self.assert_unavailable(self.poll(req_id), unsent=True)
        self.assertEqual(self.urls(), [self.config.primary_url + LEAN])

    def test_synchronous_resume_requires_exact_lane_id_and_delivery_binding(self) -> None:
        req_id = "pmreplan-" + "a" * 64 + "-1"
        body = _approval_body(req_id)
        sorry = json.dumps({**json.loads(body), "allow_sorry": True}).encode()
        for path, headers, payload in (
            (LEAN, {**RESUME, **PMEV}, body),
            (DAG, RESUME, _sample_dag_body(req_id)),
            ("/v1/enqueue-runner", RESUME, body),
            (STATUS, RESUME, _approval_body(req_id, "/v1/enqueue")),
            (LEAN, RESUME, _sample_lean_body(req_id)),
            (LEAN, RESUME, sorry),
            (LEAN, RESUME, _approval_body(req_id, capability=DRAFT)),
            (LEAN, RESUME, _approval_body(req_id, capability="lean4:dag-l2")),
            (LEAN, RESUME, _approval_body("pmreplan-" + "a" * 63 + "-1")),
            (LEAN, RESUME, _approval_body("merge-1-2-" + "a" * 33 + "-0")),
            (LEAN, RESUME, _approval_body("closure-4-" + "a" * 40 + "-x")),
            (LEAN, RESUME, _approval_body("v4-" + "a" * 48)),
            (LEAN, {"X-ProofMesh-Verifier-Resume": "beta"}, body),
        ):
            with self.subTest(path=path, headers=headers, payload=payload):
                self.assertEqual(self.app.handle("POST", path, headers, payload).status, 400)
        self.admit.assert_not_called()
        self.forward.assert_not_called()
        self.assertIsNone(self.store.lookup(req_id))

    def test_same_id_cannot_change_payload_channel_or_endpoint(self) -> None:
        original = _sample_lean_body("bound", DRAFT)
        self.forward.return_value = self.accepted("bound", "replayed")
        self.assertEqual(self.app.handle("POST", LEAN, {}, original).status, 200)
        changed = json.loads(original)
        changed["signatures"] = ["theorem changed : True"]
        for path, headers, payload in (
            (LEAN, {}, _sample_lean_body("bound", DRAFT, source="changed")),
            (LEAN, {}, json.dumps(changed).encode()),
            (LEAN, PMEV, original),
            (DAG, {}, _sample_dag_body("bound")),
            ("/v1/enqueue", {}, b'{"request_id":"bound"}'),
            ("/v1/enqueue-runner", {}, original),
        ):
            with self.subTest(path=path, headers=headers):
                self.assertEqual(self.app.handle("POST", path, headers, payload).status, 409)
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN])
        self.admit.assert_called_once()
        self.assertEqual(self.store.lookup("bound"), "beta_lean")

    def test_concurrent_claims_across_connections_only_send_once(self) -> None:
        other = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(other.close)
        # A second router with admission off must see the first router's claim.
        peer = router_mod.PmevGrayRouterApp(self.config, other)
        sending, release = threading.Event(), threading.Event()
        body = _sample_lean_body("race", DRAFT)

        def hold_ack(*args: Any, **kwargs: Any) -> Any:
            if sending.is_set():
                self.fail("second sender reached the transport")
            sending.set()
            self.assertTrue(release.wait(timeout=5))
            return self.accepted("race")

        self.forward.side_effect = hold_ack
        with ThreadPoolExecutor(max_workers=1) as pool:
            first = pool.submit(self.app.handle, "POST", LEAN, {}, body)
            try:
                self.assertTrue(sending.wait(timeout=5))
                self.assertEqual(other.lookup("race"), "beta_lean")
                self.assert_unavailable(peer.handle("POST", LEAN, {}, body))
                self.assertEqual(peer.handle("POST", LEAN, PMEV, body).status, 409)
            finally:
                release.set()
            self.assertEqual(first.result(timeout=5).status, 200)
        replay = peer.handle("POST", LEAN, {}, body)
        self.assertEqual(json.loads(replay.body)["status"], "replayed")
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN])

    def test_concurrent_cold_start_and_same_id_claim_share_one_send(self) -> None:
        config = dataclasses.replace(self.config, db_path=self.config.db_path + ".fresh")
        self.forward.return_value = self.accepted("cold")
        payload = _sample_lean_body("cold", DRAFT)
        start = threading.Barrier(8, timeout=10)

        def submit() -> tuple[str | None, Any]:
            start.wait()
            store = router_mod.RouteStore(config.db_path)
            try:
                app = router_mod.PmevGrayRouterApp(config, store)
                reply = app.handle("POST", LEAN, {}, payload)
                return store.lookup("cold"), reply
            finally:
                store.close()

        with ThreadPoolExecutor(max_workers=8) as pool:
            futures = [pool.submit(submit) for _ in range(8)]
            results = [future.result(timeout=15) for future in futures]
        acks = []
        for owner, reply in results:
            self.assertEqual(owner, "primary")
            if reply.status == 503:
                self.assert_unavailable(reply)
            else:
                self.assertEqual(reply.status, 200)
                acks.append(json.loads(reply.body)["status"])
        self.assertEqual(acks.count("enqueued"), 1)
        self.assertTrue(set(acks) <= {"enqueued", "replayed"})
        self.assertEqual(self.urls(), [self.config.primary_url + LEAN])

    def test_history_is_query_only_and_not_evicted_by_age(self) -> None:
        self.store.record("historical", "beta", now=1)
        self.store.record("historical", "primary")
        self.store.record("dag-old", "beta_dag", now=1)
        # Previous GC discarded every old assignment on the 256th write.
        for index in range(256):
            self.store.record(f"later-{index}", "primary")
        self.restart_at_zero()
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, _sample_lean_body("historical")))
        self.assert_unavailable(self.app.handle("POST", DAG, {}, _sample_dag_body("dag-old")))
        self.forward.return_value = router_mod.UpstreamReply(404, b'{"error":"not_found"}')
        self.assert_unavailable(self.poll("historical"))
        self.assert_unavailable(self.poll("dag-old"))
        self.assertEqual(self.poll("unknown-legacy").status, 404)
        self.assertEqual(
            self.urls(),
            [
                self.config.beta_url + STATUS,
                self.config.beta_dag_url + STATUS,
                self.config.primary_url + STATUS,
            ],
        )

    def test_discovered_legacy_primary_job_cannot_be_enqueued_on_another_backend(self) -> None:
        self.assertIsNone(self.store.lookup("old-primary"))
        self.forward.return_value = router_mod.UpstreamReply(
            200, b'{"request_id":"old-primary","state":"queued"}'
        )
        self.assertEqual(self.poll("old-primary").status, 200)
        self.restart_at_zero()
        self.assertEqual(self.store.lookup("old-primary"), "primary")
        for path, headers, payload in (
            (LEAN, PMEV, _sample_lean_body("old-primary", DRAFT)),
            (DAG, {}, _sample_dag_body("old-primary")),
            (LEAN, {}, _sample_lean_body("old-primary", DRAFT)),
        ):
            with self.subTest(path=path, headers=headers):
                self.assert_unavailable(self.app.handle("POST", path, headers, payload))
        self.assertEqual(self.store.lookup("old-primary"), "primary")
        self.assertEqual(self.poll("old-primary").status, 200)
        self.assertEqual(self.urls(), [self.config.primary_url + STATUS] * 2)

    def test_first_probe_200_requires_a_matching_id_before_pinning_primary(self) -> None:
        payload = _sample_lean_body("probe", DRAFT)
        for malformed in (
            b"not JSON",
            b'{"state":"queued"}',
            b'{"request_id":"wrong"}',
            b'{"request":{"request_id":"wrong"}}',
            b'{"request_id":"probe","request":{"request_id":"wrong"}}',
            b'{"request_id":"wrong","request":{"request_id":"probe"}}',
        ):
            with self.subTest(response=malformed):
                self.forward.reset_mock()
                self.forward.side_effect = [
                    router_mod.UpstreamReply(200, malformed),
                    router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
                ]
                self.assert_unavailable(self.poll("probe"))
                self.assert_unavailable(self.app.handle("POST", LEAN, PMEV, payload))
                self.assertEqual(self.poll("probe").status, 404)
                self.assertEqual(self.urls(), [self.config.primary_url + STATUS] * 2)

    def test_first_probe_accepts_nested_legacy_request_id_and_preserves_owner(self) -> None:
        self.forward.side_effect = [
            router_mod.UpstreamReply(200, b'{"request":{"request_id":"nested"},"state":"queued"}'),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
        ]
        self.assertEqual(self.poll("nested").status, 200)
        self.restart_at_zero()
        self.assert_unavailable(self.poll("nested"))
        self.assert_unavailable(self.app.handle("POST", LEAN, PMEV, _sample_lean_body("nested")))
        self.assertEqual(self.urls(), [self.config.primary_url + STATUS] * 2)

    def test_querying_legacy_primary_blocks_a_racing_explicit_enqueue(self) -> None:
        other = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(other.close)
        peer = router_mod.PmevGrayRouterApp(self.config, other)
        pending, release = threading.Event(), threading.Event()

        def hold_status(**kwargs: Any) -> Any:
            self.assertEqual(kwargs["url"], self.config.primary_url + STATUS)
            pending.set()
            self.assertTrue(release.wait(timeout=5))
            return router_mod.UpstreamReply(200, b'{"request_id":"querying","state":"queued"}')

        self.forward.side_effect = hold_status
        with ThreadPoolExecutor(max_workers=1) as pool:
            poll = pool.submit(self.poll, "querying")
            try:
                self.assertTrue(pending.wait(timeout=5))
                payload = _sample_lean_body("querying", DRAFT)
                self.assert_unavailable(peer.handle("POST", LEAN, PMEV, payload))
            finally:
                release.set()
            self.assertEqual(poll.result(timeout=5).status, 200)
        self.assertEqual(self.store.lookup("querying"), "primary")
        self.assertEqual(self.urls(), [self.config.primary_url + STATUS])

    def test_unknown_primary_can_recover_from_failed_polls_before_first_submission(self) -> None:
        self.forward.side_effect = [
            router_mod.UpstreamUnreachableError("offline", uncommitted=True),
            router_mod.UpstreamReply(503, b'{"error":"busy"}'),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
            self.accepted("fresh"),
        ]
        body = _sample_lean_body("fresh", DRAFT)
        self.assert_unavailable(self.poll("fresh"))
        self.assert_unavailable(self.app.handle("POST", LEAN, PMEV, body))
        self.restart_at_zero()
        self.assert_unavailable(self.poll("fresh"))
        self.assert_unavailable(self.app.handle("POST", LEAN, PMEV, body))
        self.assertEqual(self.poll("fresh").status, 404)
        self.assertEqual(self.poll("fresh").status, 404)
        self.assertEqual(self.app.handle("POST", LEAN, PMEV, body).status, 200)
        self.assertEqual(self.store.lookup("fresh"), "beta_lean")
        self.assertEqual(
            self.urls(), [self.config.primary_url + STATUS] * 4 + [self.config.beta_url + LEAN]
        )

    def test_legacy_upsert_and_gc_cannot_erase_an_assignment(self) -> None:
        self.store.record("legacy", "primary", now=1)
        legacy = sqlite3.connect(self.config.db_path, isolation_level=None)
        self.addCleanup(legacy.close)
        with self.assertRaises(sqlite3.IntegrityError):
            legacy.execute(
                """
                INSERT INTO beta_routes (request_id, backend, created_at)
                VALUES ('legacy', 'beta_lean', 2)
                ON CONFLICT(request_id) DO UPDATE SET
                    backend = excluded.backend,
                    created_at = excluded.created_at
                """
            )
        with self.assertRaises(sqlite3.IntegrityError):
            legacy.execute("DELETE FROM beta_routes WHERE created_at < 3")
        self.assertEqual(self.store.lookup("legacy"), "primary")

    def test_store_errors_before_send_and_during_fallback_stop_dispatch(self) -> None:
        body = _sample_lean_body("failure", DRAFT)
        with self.assertLogs(router_mod.LOG, level="ERROR"):
            with patch.object(self.store, "claim", side_effect=sqlite3.OperationalError("busy")):
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
            self.forward.assert_not_called()
            self.forward.side_effect = router_mod.UpstreamUnreachableError("refused", uncommitted=True)
            with patch.object(self.store, "transition", side_effect=sqlite3.OperationalError("busy")):
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.restart_at_zero()
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.assertEqual(self.store.lookup("failure"), "beta_lean")
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN])

    def test_journal_failure_after_acceptance_cannot_reopen_dispatch(self) -> None:
        body = _sample_lean_body("accepted", DRAFT)
        self.forward.return_value = self.accepted("accepted")
        with self.assertLogs(router_mod.LOG, level="ERROR"):
            with patch.object(self.store, "transition", side_effect=sqlite3.OperationalError("busy")):
                self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.restart_at_zero()
        self.assert_unavailable(self.app.handle("POST", LEAN, {}, body))
        self.assertEqual(self.store.lookup("accepted"), "beta_lean")
        self.assertEqual(self.urls(), [self.config.beta_url + LEAN])

    def test_only_compatible_drafts_can_be_admitted(self) -> None:
        for index, changes in enumerate(
            [
                {"required_modules": ["Private.Dependency"]},
                {"legacy_extension": True},
                {"source": "wrong digest"},
                {"signatures": []},
            ]
        ):
            with self.subTest(changes=changes):
                req_id = f"legacy-{index}"
                payload = json.loads(_sample_lean_body(req_id, DRAFT))
                payload.update(changes)
                self.forward.return_value = self.accepted(req_id)
                result = self.app.handle("POST", LEAN, {}, json.dumps(payload).encode())
                self.assertEqual(result.status, 200)
                self.assertEqual(self.store.lookup(req_id), "primary")
        for req_id, path, body in (
            ("formal", LEAN, _sample_lean_body("formal")),
            ("disk", "/v1/enqueue", b'{"request_id":"disk"}'),
            ("runner", "/v1/enqueue-runner", b'{"request":{"request_id":"runner"}}'),
        ):
            self.forward.return_value = self.accepted(req_id)
            self.assertEqual(self.app.handle("POST", path, {}, body).status, 200)
            self.assertEqual(self.store.lookup(req_id), "primary")
            self.assertEqual(self.urls()[-1], self.config.primary_url + path)
        self.admit.assert_not_called()

    def test_invalid_channel_or_request_id_never_claims_a_route(self) -> None:
        for path, channel, body in (
            (LEAN, "unknown", _sample_lean_body("invalid", DRAFT)),
            (DAG, "default", _sample_dag_body("invalid")),
            (DAG, "unknown", _sample_dag_body("invalid")),
            (LEAN, "pmev", b'{"request":{"request_id":""}}'),
            (LEAN, "pmev", b'{"request":{"request_id":"a","request_id":"b"}}'),
            (DAG, "pmev", b'{"request":{}}'),
            (STATUS, "", b'{"request_id":" "}'),
            ("/v1/enqueue", "pmev", b'{"request_id":"invalid"}'),
            ("/v1/enqueue-runner", "pmev", b'{"request":{"request_id":"invalid"}}'),
        ):
            with self.subTest(path=path, channel=channel):
                headers = {"X-ProofMesh-Verifier-Channel": channel}
                self.assertEqual(self.app.handle("POST", path, headers, body).status, 400)
        self.assertIsNone(self.store.lookup("invalid"))
        self.forward.assert_not_called()

    def test_source_limits_are_utf8_bytes_for_both_channels(self) -> None:
        for mib, headers in ((2, {}), (8, PMEV)):
            with self.subTest(mib=mib):
                self.forward.reset_mock()
                # Character count alone would incorrectly let the extra byte through.
                source = "α" * (mib * 1024 * 1024 // 2)
                req_id = f"ok-{mib}"
                valid = _sample_lean_body(req_id, DRAFT, source)
                invalid = _sample_lean_body("over", DRAFT, source + "x")
                self.forward.return_value = self.accepted(req_id)
                self.assertEqual(self.app.handle("POST", LEAN, headers, valid).status, 200)
                self.assertEqual(self.app.handle("POST", LEAN, headers, invalid).status, 413)
                self.assertIsNone(self.store.lookup("over"))
                self.assertEqual(self.urls(), [self.config.beta_url + LEAN])

    def test_wire_limits_include_envelope(self) -> None:
        for path, headers, limit, job in (
            (LEAN, {}, 2_621_440, _sample_lean_body("wire-default", DRAFT)),
            (LEAN, PMEV, 12 * 1024 * 1024, _sample_lean_body("wire-lean")),
            (DAG, PMEV, 24 * 1024 * 1024, _sample_dag_body("wire-dag")),
        ):
            with self.subTest(path=path, limit=limit):
                self.forward.reset_mock()
                req_id = json.loads(job)["request"]["request_id"]
                exact = job.ljust(limit)
                self.forward.return_value = self.accepted(req_id)
                self.assertEqual(self.app.handle("POST", path, headers, exact).status, 200)
                self.assertEqual(self.app.handle("POST", path, headers, exact + b" ").status, 413)
                self.assertEqual(self.forward.call_count, 1)


_AUTH = {"Authorization": "Bearer host"}
_SETTLE = {"Authorization": "Bearer terminal"}
_ADMIT = "/v1/admit-lean"


def _offer() -> dict[str, Any]:
    now = int(time.time() * 1000)
    return dict(pool_id="one", l1_environment="lean436", cohort="a" * 64, shared_free=4,
                review_ready=True, as_of_ms=now, valid_until_ms=now + 30000,
                l1=dict(members=4, free=4), formal_compute=dict(members=1, free=1))


def _body(rid: str, *, formal: bool = False, **changes: Any) -> bytes:
    data = json.loads(_sample_lean_body(rid, "lean4:l1" if formal else DRAFT))
    data.update(submitter_member_id="Ada")
    data.update(changes)
    return json.dumps(data).encode()


def _ack(**kwargs: Any) -> Any:
    request_id = json.loads(kwargs["body"])["request"]["request_id"]
    return RouteOwnershipTests.accepted(request_id)


def _pilot(config: Any, store: Any, sample: Any, pressure: Any) -> Any:
    reader = Mock()
    reader.has_origin.return_value = True
    reader.has_token.return_value = False
    reader.auth_header.return_value = "Bearer new"
    reader.snapshot.return_value = sample
    return router_mod.PmevGrayRouterApp(
        config, store, pools=reader, rollout=rollout_mod.Rollout(config, pressure),
    )


def _claim_in_process(config: Any, sample: Any, gate: Any, output: Any) -> None:
    store = router_mod.RouteStore(config.db_path)
    try:
        app = _pilot(config, store, sample, Mock(window=(float("inf"), 0, 1000)))
        with patch.object(router_mod, "forward_http", side_effect=_ack) as send:
            gate.wait(timeout=10)
            reply = app.handle("POST", LEAN, _AUTH, _body("twenty"))
            output.put((reply.status, [call.kwargs["url"] for call in send.call_args_list]))
    finally:
        store.close()


class AdmissionTimeoutTests(unittest.TestCase):
    def test_slow_stream_cannot_hold_poll_slot(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args: Any) -> None:
                pass

            def do_POST(self) -> None:
                self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200)
                self.send_header("Content-Length", "100")
                self.end_headers()
                for _ in range(100):
                    try:
                        self.wfile.write(b"x")
                    except OSError:
                        break
                    time.sleep(.03)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = _serve(server)
        try:
            start = time.monotonic()
            with self.assertRaises(router_mod.UpstreamUnreachableError) as failure:
                router_mod.forward_http(
                    "POST", f"http://127.0.0.1:{server.server_port}/v1/status",
                    b"{}", None, .25, bounded_exchange=True,
                )
            self.assertFalse(failure.exception.uncommitted)
            self.assertLess(time.monotonic() - start, 2.0)
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=3.0)


class AutomaticDraftTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.config = router_mod.RouterConfig(
            db_path=str(pathlib.Path(tmp) / "journal"), auto_draft=True, public_l1=True,
            pool_id="one", primary_url="http://primary.invalid", beta_url="http://beta.invalid",
            inbound_submit_token="host", primary_submit_token="old", beta_submit_token="new",
            terminal_token="terminal", primary_max_drafts=500, primary_drafts_per_minute=1000,
            primary_queue_stop=30,
        )
        self.store = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(self.store.close)
        self.sample = _offer()
        self.pressure = Mock(window=(float("inf"), 0, 1000))
        self.app = _pilot(self.config, self.store, self.sample, self.pressure)
        self.send = self.enterContext(patch.object(router_mod, "forward_http", side_effect=_ack))

    def enqueue(self, rid: str, **changes: Any) -> Any:
        return self.app.handle("POST", LEAN, _AUTH, _body(rid, **changes))

    def terminal(self, rid: str, headers: Any = _SETTLE, **changes: Any) -> Any:
        data = dict(request_id=rid, request=json.loads(_body(rid))["request"],
                    status="passed", late=False, refunded=False)
        data.update(changes)
        return self.app.handle("POST", "/v1/record_terminal", headers, json.dumps(data).encode())

    def fill(self, start: int = 1, stop: int = 20) -> None:
        for i in range(start, stop):
            self.assertEqual(self.enqueue(str(i)).status, 200)

    def test_cross_process_twentieth_offer_and_replay(self) -> None:
        self.fill()
        self.assertTrue(all(c.kwargs["url"] == self.config.primary_url + LEAN
                            for c in self.send.call_args_list))
        ctx = multiprocessing.get_context("spawn")
        gate, output = ctx.Barrier(2), ctx.Queue()
        procs = [ctx.Process(target=_claim_in_process, args=(self.config, self.sample, gate, output))
                 for _ in range(2)]
        for p in procs:
            p.start()
        for p in procs:
            p.join(timeout=15)
            if p.is_alive():
                p.kill()
                p.join()
            self.assertEqual(p.exitcode, 0)
        results = [output.get(timeout=3) for _ in procs]
        output.close()
        self.assertEqual([url for _, batch in results for url in batch],
                         [self.config.beta_url + _ADMIT])
        self.assertEqual(self.enqueue("twenty").status, 200)
        self.assertEqual(self.enqueue("twenty", submitter_member_id="Bob").status, 409)
        self.assertEqual(self.send.call_count, 19)
        self.assertEqual(self.store._conn.execute("SELECT offers FROM rollout_stage").fetchone(), (0,))

    def test_legacy_and_mismatched_inputs_do_not_consume_an_offer(self) -> None:
        self.fill()
        self.enqueue("anon", submitter_member_id=None)
        self.enqueue("module", target_module="Private")
        big = "x" * (256 * 1024)
        data = json.loads(_body("large", source=big))
        data["request"]["content_sha256"] = hashlib.sha256(big.encode()).hexdigest()
        self.app.handle("POST", LEAN, _AUTH, json.dumps(data).encode())
        self.sample["l1_environment"] = "other"
        self.enqueue("env")
        self.sample["l1_environment"] = "lean436"
        self.assertTrue(all(c.kwargs["url"] == self.config.primary_url + LEAN
                            for c in self.send.call_args_list))
        self.enqueue("counted")
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + _ADMIT)
        self.assertEqual(self.send.call_args.kwargs["extra_req_headers"], {"X-ProofMesh-Pool-Id": "one"})
        self.assertEqual(self.send.call_args.kwargs["auth_header"], "Bearer new")

    def test_public_l1_needs_both_switch_and_fresh_offer_never_falls_back(self) -> None:
        cfg = dataclasses.replace(self.config, public_l1=False)
        off = _pilot(cfg, self.store, self.sample, self.pressure)
        headers = {**_AUTH, **PMEV}
        for i, (app, hdrs, ready) in enumerate((
            (off, headers, True), (self.app, _AUTH, True), (self.app, headers, False),
        )):
            self.sample["review_ready"] = ready
            rid = "pmformal-" + str(i) * 64
            result = app.handle("POST", LEAN, hdrs, _body(rid, formal=True))
            self.assertIs(json.loads(result.body)["uncommitted"], True)
        self.send.assert_not_called()
        self.sample["review_ready"] = True
        rid = "pmformal-" + "a" * 64
        body = _body(rid, formal=True)
        self.assertEqual(self.app.handle("POST", LEAN, PMEV, body).status, 401)
        self.send.side_effect = router_mod.UpstreamUnreachableError("refused", uncommitted=True)
        self.assertEqual(self.app.handle("POST", LEAN, headers, body).status, 503)
        self.assertEqual(self.send.call_count, 1)
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + _ADMIT)
        self.assertEqual(self.send.call_args.kwargs["extra_req_headers"], {
            "X-ProofMesh-Verifier-Channel": "pmev", "X-ProofMesh-Pool-Id": "one",
            "X-ProofMesh-Public-L1": "1",
        })

    def _trial_clock(self, **settings: Any) -> Any:
        """Start with a 0/0 formal pool and publish a new cached offer on each tick."""
        self.config = dataclasses.replace(self.config, **settings)
        self.sample["shared_free"] = 1
        stamp = self.sample["as_of_ms"]
        self.next_offer = dict(self.sample, as_of_ms=stamp + 50)
        self.sample["formal_compute"] = dict(members=0, free=0)
        self.app = _pilot(self.config, self.store, self.sample, self.pressure)
        clock = self.enterContext(patch.object(router_mod, "time"))
        clock.monotonic.return_value = 100.0
        clock.time.side_effect = lambda: stamp / 1000 + 0.01 + (clock.monotonic.return_value - 100)

        def advance(delay: float) -> None:
            self.assertGreater(delay, 0)
            self.assertLessEqual(delay, 0.100001)
            self.assertLessEqual(clock.sleep.call_count, 40)
            clock.monotonic.return_value += delay
            self.app.pools.snapshot.return_value = self.next_offer

        clock.sleep.side_effect = advance
        return clock

    def test_public_l1_wait_configuration_and_default_fast_refusal(self) -> None:
        key = "ROUTER_PUBLIC_L1_WAIT_MS"
        for env, value in (({}, 0), ({key: "0"}, 0), ({key: "1"}, 1), ({key: "3000"}, 3000)):
            with self.subTest(env=env), patch.object(router_mod.os, "environ", env):
                cfg = router_mod.RouterConfig.from_env()
                self.assertEqual(cfg.public_l1_wait_ms, value)
                self.assertFalse(cfg.public_l1)
        for invalid in ("-1", "3001", "1.5", "abc"):
            with self.subTest(invalid=invalid), patch.object(router_mod.os, "environ", {key: invalid}):
                with self.assertRaises(ValueError):
                    router_mod.RouterConfig.from_env()
        clock = self._trial_clock()
        self.assertEqual(self.config.public_l1_wait_ms, 0)
        body = _body("pmformal-" + "a" * 64, formal=True)
        reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        clock.sleep.assert_not_called()
        self.send.assert_not_called()
        self.app.pools.snapshot.return_value = dict(self.next_offer, as_of_ms=self.sample["as_of_ms"])
        ready = _body("pmformal-" + "b" * 64, formal=True)
        self.assertEqual(self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, ready).status, 200)
        self.assertNotIn("send_deadline", self.send.call_args.kwargs)
        self.assertEqual(self.send.call_args.kwargs["timeout_secs"], self.config.forward_timeout_secs)

    def test_public_l1_wait_only_for_eligible_explicit_empty_pool(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000)
        headers = {**_AUTH, **PMEV}
        off = _pilot(dataclasses.replace(self.config, public_l1=False),
                     self.store, self.sample, self.pressure)
        stamp = self.sample["as_of_ms"]
        for i, (app, hdrs, sample, changes) in enumerate((
            (off, headers, self.sample, {}),
            (self.app, _AUTH, self.sample, {}),
            (self.app, headers, self.sample, {"allow_sorry": True}),
            (self.app, headers, self.sample, {"target_module": "Private"}),
            (self.app, headers, None, {}),
            (self.app, headers, dict(self.sample, pool_id="two"), {}),
            (self.app, headers, dict(self.sample, l1_environment="other"), {}),
            (self.app, headers, dict(self.sample, valid_until_ms=stamp), {}),
            (self.app, headers, dict(self.sample, as_of_ms=stamp + 500), {}),
            (self.app, headers, dict(self.sample, shared_free=0), {}),
            (self.app, headers, dict(self.sample, review_ready=False), {}),
            (self.app, headers, dict(self.sample, formal_compute=dict(members=1, free=0)), {}),
            (self.app, headers, dict(self.sample, formal_compute=dict(members=0, free=1)), {}),
        )):
            with self.subTest(case=i):
                app.pools.snapshot.return_value = sample
                body = _body(f"pmformal-{i:064x}", formal=True, **changes)
                reply = app.handle("POST", LEAN, hdrs, body)
                self.assertEqual(reply.status, 503)
                self.assertIs(json.loads(reply.body)["uncommitted"], True)
        body = json.loads(_body("pmformal-" + "e" * 64, formal=True))
        body["request"]["environment_id"] = ""
        self.app.pools.snapshot.return_value = dict(self.sample, l1_environment="")
        self.assertEqual(self.app.handle("POST", LEAN, headers, json.dumps(body).encode()).status, 503)
        self.send.assert_not_called()
        body = _body("pmformal-" + "f" * 64, formal=True)
        self.app.pools.snapshot.return_value = self.sample
        self.assertEqual(self.app.handle("POST", LEAN, PMEV, body).status, 401)
        self.app.pools.snapshot.return_value = dict(self.next_offer, as_of_ms=stamp)
        self.assertEqual(self.app.handle("POST", LEAN, headers, body).status, 200)
        clock.sleep.assert_not_called()
        self.send.assert_called_once()

    def test_public_l1_wait_rechecks_cache_and_never_revives_unsent(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=250)
        headers = {**_AUTH, **PMEV}
        stamp, ready = self.sample["as_of_ms"], self.next_offer
        for i, offer in enumerate((
            None, dict(ready, as_of_ms=stamp - 1, valid_until_ms=stamp + 1000),
            dict(ready, as_of_ms=stamp), dict(ready, valid_until_ms=stamp + 60),
            dict(ready, as_of_ms=stamp + 1000), dict(ready, l1_environment="other"),
            dict(ready, pool_id="two"), dict(ready, shared_free=0), dict(ready, review_ready=False),
            dict(ready, formal_compute=dict(members=1, free=0)),
            dict(ready, formal_compute=dict(members=0, free=1)),
        )):
            with self.subTest(offer=offer):
                clock.monotonic.return_value = 100.0
                clock.sleep.reset_mock()
                self.app.pools.snapshot.return_value = self.sample
                self.next_offer = offer
                rid = f"pmformal-{i:064x}"
                body = _body(rid, formal=True)
                reply = self.app.handle("POST", LEAN, headers, body)
                self.assertEqual(reply.status, 503)
                self.assertIs(json.loads(reply.body)["uncommitted"], True)
                self.assertEqual(self.store.get(rid).phase, "unsent")
                self.assertAlmostEqual(clock.monotonic.return_value, 100.25)
                self.app.pools.snapshot.return_value = ready
                replay = self.app.handle("POST", LEAN, headers, body)
                self.assertIs(json.loads(replay.body)["uncommitted"], True)
                self.assertAlmostEqual(clock.monotonic.return_value, 100.25)
        self.send.assert_not_called()

    def test_public_l1_wait_rechecks_before_a_short_budget_expires(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=50)
        self.next_offer["as_of_ms"] = self.sample["as_of_ms"] + 30
        headers = {**_AUTH, **PMEV}
        body = _body("pmformal-" + "a" * 64, formal=True)
        self.assertEqual(self.app.handle("POST", LEAN, headers, body).status, 200)
        self.assertLess(clock.monotonic.return_value, 100.05)
        clock.sleep.assert_called_once()
        self.send.assert_called_once()

    def test_public_l1_wait_sends_once_with_remaining_budget(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=1.0)
        headers = {**_AUTH, **PMEV}
        body = _body("pmformal-" + "a" * 64, formal=True)
        claim = self.store.claim

        def delayed_claim(*args: Any, **kwargs: Any) -> Any:
            clock.monotonic.return_value += 0.125
            return claim(*args, **kwargs)

        with patch.object(self.store, "claim", side_effect=delayed_claim):
            self.assertEqual(self.app.handle("POST", LEAN, headers, body).status, 200)
        replay = self.app.handle("POST", LEAN, headers, body)
        self.assertEqual(json.loads(replay.body)["status"], "replayed")
        clock.sleep.assert_called_once()
        self.assertAlmostEqual(clock.sleep.call_args.args[0], 0.1)
        self.send.assert_called_once()
        sent = self.send.call_args.kwargs
        self.assertAlmostEqual(sent["timeout_secs"], 0.775)
        self.assertEqual(sent["send_deadline"], 101.0)
        self.assertEqual(sent["url"], self.config.beta_url + _ADMIT)
        self.assertEqual(sent["body"], body)
        self.assertEqual(sent["auth_header"], "Bearer new")
        self.assertEqual(sent["extra_req_headers"], {
            **PMEV, "X-ProofMesh-Pool-Id": "one", "X-ProofMesh-Public-L1": "1",
        })

    def test_public_l1_wait_rechecks_review_before_promotion(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=250)
        resolve = self.store.resolve_wait

        def change_offer(*args: Any, **kwargs: Any) -> Any:
            # Review disappeared between polling the cache and taking the write lock.
            self.app.pools.snapshot.return_value = dict(self.next_offer, review_ready=False)
            return resolve(*args, **kwargs)

        body = _body("pmformal-" + "a" * 64, formal=True)
        with patch.object(self.store, "resolve_wait", side_effect=change_offer):
            reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.assertAlmostEqual(clock.monotonic.return_value, 100.25)
        self.send.assert_not_called()

    def test_public_l1_wait_stops_at_shorter_forward_deadline(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=0.05)
        body = _body("pmformal-" + "a" * 64, formal=True)
        reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.assertAlmostEqual(clock.monotonic.return_value, 100.05)
        self.send.assert_not_called()

    def test_public_l1_wait_ready_offer_loses_budget_before_claim(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=1.0)
        self.app.pools.snapshot.return_value = dict(self.next_offer, as_of_ms=self.sample["as_of_ms"])
        claim = self.store.claim

        def delayed_claim(*args: Any, **kwargs: Any) -> Any:
            clock.monotonic.return_value = 101.0
            return claim(*args, **kwargs)

        rid = "pmformal-" + "a" * 64
        with patch.object(self.store, "claim", side_effect=delayed_claim):
            reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, _body(rid, formal=True))
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.assertEqual(self.store.get(rid).phase, "unsent")
        clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_public_l1_wait_promotion_before_cutoff_can_commit_after_cutoff(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=45.0)
        resolve = self.store.resolve_wait

        def delayed_commit(*args: Any, **kwargs: Any) -> Any:
            clock.monotonic.return_value = 102.99
            route, promoted = resolve(*args, **kwargs)
            self.assertTrue(promoted)
            self.assertEqual(route.phase, "pending")
            clock.monotonic.return_value = 103.01
            return route, promoted

        body = _body("pmformal-" + "a" * 64, formal=True)
        with patch.object(self.store, "resolve_wait", side_effect=delayed_commit):
            for status in ("enqueued", "replayed"):
                reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
                self.assertEqual(reply.status, 200)
                self.assertEqual(json.loads(reply.body)["status"], status)
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["send_deadline"], 145.0)
        self.assertAlmostEqual(self.send.call_args.kwargs["timeout_secs"], 41.99)

    def test_public_l1_wait_budget_exhausted_after_promotion_keeps_pending(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=1.0)
        resolve = self.store.resolve_wait

        def delayed_commit(*args: Any, **kwargs: Any) -> Any:
            result = resolve(*args, **kwargs)
            clock.monotonic.return_value = 101.0
            return result

        rid = "pmformal-" + "a" * 64
        body = _body(rid, formal=True)
        with patch.object(self.store, "resolve_wait", side_effect=delayed_commit):
            for _ in range(2):
                reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
                self.assertEqual(reply.status, 503)
                self.assertIs(json.loads(reply.body)["uncommitted"], False)
                self.assertEqual(self.store.get(rid).phase, "pending")
        self.send.assert_not_called()

    # Keep the real transport for the deadline test below. setUp mocks it for all other sends.
    _transport = staticmethod(router_mod.forward_http)

    def test_public_l1_wait_absolute_deadline_before_first_request_byte(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000, forward_timeout_secs=1.0)

        stages = ("transport_entry", "before_connect", "connected", "connect_timeout", "before_write")
        for i, stage in enumerate(stages):
            with (
                self.subTest(stage=stage),
                patch.object(router_mod.http.client, "HTTPConnection") as connection,
                patch.object(router_mod.threading, "Timer") as timer,
            ):
                clock.monotonic.return_value = 100.0
                self.app.pools.snapshot.return_value = self.sample
                self.send.reset_mock()
                conn = connection.return_value

                def delayed_forward(**kwargs: Any) -> Any:
                    # A pause here must not restart the timeout at transport entry.
                    clock.monotonic.return_value = 101.01 if stage == "transport_entry" else 100.6
                    return self._transport(**kwargs)

                def expire(*args: Any, **kwargs: Any) -> Any:
                    clock.monotonic.return_value = 101.01
                    if stage == "connect_timeout":
                        raise TimeoutError("connect timed out")
                    return conn

                self.send.side_effect = delayed_forward
                if stage == "before_connect":
                    connection.side_effect = expire
                elif stage == "before_write":
                    timer.return_value.start.side_effect = expire
                else:
                    conn.connect.side_effect = expire
                rid = f"pmformal-{i:064x}"
                body = _body(rid, formal=True)
                for _ in range(2):
                    reply = self.app.handle("POST", LEAN, {**_AUTH, **PMEV}, body)
                    self.assertEqual(reply.status, 503)
                    self.assertIs(json.loads(reply.body)["uncommitted"], False)
                    self.assertEqual(self.store.get(rid).phase, "pending")
                self.send.assert_called_once()
                self.assertEqual(self.send.call_args.kwargs["send_deadline"], 101.0)
                self.assertEqual(clock.monotonic.return_value, 101.01)
                conn.request.assert_not_called()
                if stage == "transport_entry":
                    connection.assert_not_called()
                    continue
                self.assertAlmostEqual(connection.call_args.kwargs["timeout"], 0.4)
                self.assertEqual(conn.connect.call_count, int(stage != "before_connect"))
                conn.close.assert_called_once()
                if stage == "before_write":
                    self.assertAlmostEqual(timer.call_args.args[0], 0.4)
                    timer.return_value.cancel.assert_called_once()
                else:
                    timer.assert_not_called()

    def test_public_l1_wait_lost_reply_stays_on_original_pool_after_switch_off(self) -> None:
        clock = self._trial_clock(public_l1_wait_ms=3000)
        headers = {**_AUTH, **PMEV}
        rid = "pmformal-" + "a" * 64
        body = _body(rid, formal=True)
        self.send.side_effect = [
            router_mod.UpstreamUnreachableError("lost", uncommitted=False),
            router_mod.UpstreamReply(404, b'{"error":"not_found"}'),
        ]
        first = self.app.handle("POST", LEAN, headers, body)
        self.assertEqual(first.status, 503)
        self.assertIs(json.loads(first.body)["uncommitted"], False)
        clock.monotonic.return_value += 10
        cfg = dataclasses.replace(self.config, public_l1=False, public_l1_wait_ms=0,
                                  pool_id="two", beta_url="http://two.invalid", beta_submit_token="two")
        off = _pilot(cfg, self.store, self.next_offer, self.pressure)
        poll = json.dumps({"request_id": rid}).encode()
        for path, data in ((LEAN, body), (STATUS, poll), (LEAN, body)):
            reply = off.handle("POST", path, headers if path == LEAN else _AUTH, data)
            self.assertEqual(reply.status, 503)
            self.assertIs(json.loads(reply.body)["uncommitted"], False)
        self.assertEqual(self.store.get(rid).phase, "pending")
        self.assertEqual([call.kwargs["url"] for call in self.send.call_args_list],
                         [self.config.beta_url + _ADMIT, self.config.beta_url + STATUS])
        off.pools.auth_header.assert_called_once_with("one", self.config.beta_url)
        clock.sleep.assert_called_once()

    def test_credential_bound_terminal_idempotence_and_release(self) -> None:
        with self.assertRaises(ValueError):
            _pilot(dataclasses.replace(self.config, terminal_token="host"),
                   self.store, self.sample, self.pressure)
        self.fill(stop=21)
        self.assertEqual(self.terminal("20", _AUTH).status, 401)
        self.assertEqual(self.terminal("20", {}).status, 401)
        self.assertEqual(self.terminal("20", status="refunded", refunded=True).status, 400)
        self.assertEqual(self.terminal("unknown").status, 404)
        bad = json.loads(_body("20"))["request"]
        bad["work_version"] += 1
        self.assertEqual(self.terminal("20", request=bad).status, 409)
        self.fill(21, 41)
        self.assertEqual(self.store.lookup("40"), "primary")
        for _ in range(2):
            self.assertEqual(json.loads(self.terminal("20").body), {"ok": True, "request_id": "20"})
        self.assertEqual(self.terminal("20", status="failed").status, 409)
        self.fill(41, 61)
        self.assertEqual(self.store.lookup("60"), "beta_lean")

    def _refused(self, rid: str, **changes: Any) -> Any:
        data = dict(pool_id="one", request_id=rid, error="queue_capacity_exceeded",
                    body_sha256=hashlib.sha256(_body(rid)).hexdigest(), sealed=True)
        data.update(changes)
        return router_mod.UpstreamReply(503, json.dumps(data).encode(), "application/json")

    def test_only_exact_sealed_refusal_permits_transfer(self) -> None:
        self.fill()
        for edits in ({"pool_id": "two"}, {"sealed": 1}, {"request_id": "wrong"},
                      {"body_sha256": "1" * 64}, {"extra": True}):
            self.assertFalse(router_mod._sealed_refusal(
                self._refused("20", **edits), "20", "one", _body("20")))
        self.send.side_effect = [self._refused("20"), RouteOwnershipTests.accepted("20")]
        self.assertEqual(self.enqueue("20").status, 200)
        self.assertEqual(self.store.lookup("20"), "primary")
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.primary_url + LEAN)
        self.assertIsNone(self.send.call_args.kwargs["extra_req_headers"])
        self.assertEqual(self.send.call_args.kwargs["auth_header"], "Bearer old")
        self.assertEqual(self.enqueue("20").status, 200)

    def test_pressure_and_minutes_bound_initial_and_transferred_jobs_together(self) -> None:
        config = dataclasses.replace(self.config, primary_drafts_per_minute=95)
        self.app = _pilot(config, self.store, self.sample, self.pressure)

        def busy(**kwargs: Any) -> Any:
            rid = json.loads(kwargs["body"])["request"]["request_id"]
            if kwargs["url"].endswith(_ADMIT):
                return self._refused(rid)
            return _ack(**kwargs)

        self.send.side_effect = busy
        answers = [self.enqueue(str(i)) for i in range(1, 101)]
        self.assertEqual(sum(a.status == 200 for a in answers), 95)
        self.assertTrue(all(json.loads(a.body)["uncommitted"] for a in answers[95:]))
        self.assertEqual(sum(c.kwargs["url"] == config.primary_url + LEAN
                             for c in self.send.call_args_list), 95)
        self.assertEqual(self.store.get("100").phase, "unsent")
        self.assertEqual(self.terminal("100").status, 409)
        self.assertEqual(self.app.handle("POST", LEAN, _AUTH, _body("trusted", formal=True)).status, 200)

    def test_recheck_pressure_before_fallback(self) -> None:
        self.fill()

        def refused(**kwargs: Any) -> Any:
            self.pressure.window = (0, 0, 0)
            raise router_mod.UpstreamUnreachableError("refused", uncommitted=True)

        self.send.side_effect = refused
        self.assertIs(json.loads(self.enqueue("20").body)["uncommitted"], True)
        self.assertIs(json.loads(self.enqueue("21").body)["uncommitted"], True)
        self.assertEqual(self.send.call_count, 20)
        self.assertEqual(self.store.get("20").phase, "unsent")

    def test_unknown_pins_origin_on_restart_and_requires_three_unique_recovery_samples(self) -> None:
        self.fill()
        self.send.side_effect = [router_mod.UpstreamReply(503, b'{"error":"queue_capacity_exceeded"}',
                                                          "application/json")]
        self.assertIs(json.loads(self.enqueue("20").body)["uncommitted"], False)
        store = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(store.close)
        changed = dataclasses.replace(self.config, beta_url="http://new.invalid")
        self.app = _pilot(changed, store, self.sample, self.pressure)
        self.send.side_effect = [router_mod.UpstreamReply(404, b"{}")]
        self.app.handle("POST", STATUS, _AUTH, b'{"request_id":"20"}')
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + STATUS)
        self.send.side_effect = _ack
        self.fill(21, 41)
        self.assertEqual(self.store.lookup("40"), "primary")
        self.assertEqual(self.terminal("20", late=True, refunded=True).status, 200)
        for i in range(3):
            time.sleep(.005)
            self.sample.update(_offer())
            if i == 0:
                self.fill(41, 61)
                self.assertEqual(self.store.lookup("60"), "primary")
            else:
                self.enqueue(f"recover-{i}")
        self.fill(61, 80)
        self.assertEqual(self.store.lookup("79"), "beta_lean")

    def test_step_up_and_demote_only_with_fresh_settlements(self) -> None:
        clock = self.enterContext(patch.object(router_mod, "time", wraps=time))
        clock.time.return_value = time.time() + 1

        def complete(start: int, stop: int, *, slow: bool = False) -> list[int]:
            beta = []
            for i in range(start, stop):
                self.sample["as_of_ms"] = int(clock.time.return_value * 1000)
                self.sample["valid_until_ms"] = self.sample["as_of_ms"] + 10_000
                self.assertEqual(self.enqueue(str(i)).status, 200)
                selected = self.store.lookup(str(i)) == "beta_lean"
                if selected:
                    beta.append(i)
                clock.time.return_value += 2 if selected and slow else 1
                self.assertEqual(self.terminal(str(i)).status, 200)
            return beta

        self.assertEqual(complete(1, 401), list(range(20, 401, 20)))
        self.assertEqual(complete(401, 601), list(range(410, 601, 10)))
        self.assertEqual(complete(601, 611, slow=True), [605, 610])
        self.assertEqual(complete(611, 621), [620])
        self.sample["cohort"] = "b" * 64
        self.assertEqual(complete(621, 641), [640])

    def test_shared_slots_exhausted_skip_without_catch_up_and_stale_stops(self) -> None:
        self.fill()
        self.sample["shared_free"] = 0
        self.enqueue("20")
        self.assertEqual(self.store.lookup("20"), "primary")
        self.sample["shared_free"] = 1
        self.fill(21, 40)
        self.assertTrue(all(c.kwargs["url"] == self.config.primary_url + LEAN
                            for c in self.send.call_args_list))
        self.sample["valid_until_ms"] = int(time.time() * 1000) - 1
        self.enqueue("40")
        self.assertEqual(self.store.lookup("40"), "primary")

    def test_temporary_empty_pool_preserves_low_stage_without_banking_offers(self) -> None:
        self.fill(1, 10)
        self.sample.update(cohort="0" * 64, l1=dict(members=0, free=0))
        self.fill(10, 16)
        self.sample.update(_offer())
        self.fill(16, 21)
        self.assertEqual(self.store.lookup("20"), "beta_lean")
        self.assertEqual(self.terminal("20").status, 200)
        self.sample.update(cohort="0" * 64, l1=dict(members=0, free=0))
        self.fill(21, 41)
        self.sample.update(_offer())
        self.enqueue("41")
        self.assertEqual(self.store.lookup("40"), "primary")
        self.assertEqual(self.store.lookup("41"), "primary")

    def test_queue_headroom_cannot_be_reused_between_samples(self) -> None:
        self.pressure.window = (float("inf"), time.time(), 1)
        self.assertEqual(self.enqueue("first").status, 200)
        self.assertEqual(self.terminal("first").status, 200)
        self.assertEqual(self.enqueue("excess").status, 503)
        self.assertEqual(self.send.call_count, 1)

    def test_primary_inflight_limit_survives_restart_until_verified_terminal(self) -> None:
        config = dataclasses.replace(self.config, primary_max_drafts=1)
        self.enqueue("a")
        store = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(store.close)
        self.app = _pilot(config, store, self.sample, self.pressure)
        self.assertIs(json.loads(self.enqueue("b").body)["uncommitted"], True)
        self.assertEqual(self.terminal("a").status, 200)
        self.assertIs(json.loads(self.enqueue("b").body)["uncommitted"], True)
        self.assertEqual(self.enqueue("c").status, 200)
        self.assertEqual(self.send.call_count, 2)

    def test_auto_close_probes_stay_primary_without_waiting_for_a_pg_terminal(self) -> None:
        cfg = dataclasses.replace(self.config, primary_max_drafts=1, primary_drafts_per_minute=2)
        self.app = _pilot(cfg, self.store, self.sample, self.pressure)
        data = json.loads(_body("probe"))
        data["request"]["bench_id"] = "lean4-auto-close"
        self.assertEqual(self.app.handle("POST", LEAN, _AUTH, json.dumps(data).encode()).status, 200)
        self.assertEqual(self.store.lookup("probe"), "primary")
        self.assertIsNone(self.store._conn.execute("SELECT offers FROM rollout_stage").fetchone())
        self.assertEqual(self.enqueue("valid").status, 200)
        self.assertEqual(self.terminal("valid").status, 200)
        self.assertEqual(self.enqueue("throttled").status, 503)

    def test_pool_rotation_keeps_old_origin_and_its_own_credential(self) -> None:
        self.fill(stop=21)
        config = dataclasses.replace(self.config, pool_id="two", beta_url="http://two.invalid",
                                     beta_submit_token="newer")
        app = _pilot(config, self.store, self.sample, self.pressure)
        self.send.side_effect = None
        self.send.return_value = router_mod.UpstreamReply(200, json.dumps(
            {"state": "queued", "request": json.loads(_body("20"))["request"]},
        ).encode())
        self.assertEqual(app.handle("POST", STATUS, _AUTH, b'{"request_id":"20"}').status, 200)
        app.pools.auth_header.assert_called_once_with("one", self.config.beta_url)
        self.assertEqual(self.send.call_args.kwargs["auth_header"], "Bearer new")
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + STATUS)
        app.pools.auth_header.return_value = None
        self.assertEqual(app.handle("POST", STATUS, _AUTH, b'{"request_id":"20"}').status, 503)
        self.assertEqual(self.send.call_count, 21)

    def test_idle_monitor_outage_invalidates_stage_across_restart(self) -> None:
        self.fill()
        self.store.pause_pool("one")
        store = router_mod.RouteStore(self.config.db_path)
        self.addCleanup(store.close)
        self.app = _pilot(self.config, store, self.sample, self.pressure)
        self.sample.update(_offer())
        self.enqueue("20")
        self.assertEqual(self.store.lookup("20"), "primary")
        self.assertIsNone(store._conn.execute("SELECT offers FROM rollout_stage").fetchone())
        self.assertLessEqual(store._conn.execute("SELECT healthy FROM rollout_health").fetchone()[0], 1)

    def test_confirmed_primary_input_rejections_do_not_leak_execution_slots(self) -> None:
        cfg = dataclasses.replace(self.config, primary_max_drafts=1)
        self.app = _pilot(cfg, self.store, self.sample, self.pressure)
        for code in (400, 413, 422):
            self.send.side_effect = [router_mod.UpstreamReply(code, b'{"error":"rejected"}')]
            rid = f"reject-{code}"
            self.assertEqual(self.enqueue(rid).status, code)
            self.assertEqual(self.store.get(rid).phase, "unsent")
            self.assertIs(json.loads(self.enqueue(rid).body)["uncommitted"], True)
        self.send.side_effect = _ack
        self.assertEqual(self.enqueue("valid").status, 200)
        self.assertEqual(self.send.call_count, 4)

    def test_disabling_new_admissions_preserves_polls_limits_and_settlement(self) -> None:
        self.fill(stop=21)
        cfg = dataclasses.replace(self.config, auto_draft=False, public_l1=False,
                                  primary_max_drafts=19)
        off = router_mod.PmevGrayRouterApp(
            cfg, self.store, rollout=rollout_mod.Rollout(cfg, self.pressure),
        )
        self.assertIs(json.loads(off.handle("POST", LEAN, _AUTH, _body("21")).body)["uncommitted"], True)
        self.send.side_effect = None
        self.send.return_value = router_mod.UpstreamReply(200, json.dumps(
            {"state": "queued", "request": json.loads(_body("20"))["request"]},
        ).encode())
        self.assertEqual(off.handle("POST", STATUS, _AUTH, b'{"request_id":"20"}').status, 200)
        self.assertEqual(self.send.call_args.kwargs["url"], cfg.beta_url + STATUS)
        self.assertLessEqual(self.send.call_args.kwargs["timeout_secs"], 2)
        for _ in range(4):
            off._admission_polls.acquire()
        self.assertEqual(off.handle("POST", STATUS, _AUTH, b'{"request_id":"20"}').status, 503)
        self.assertEqual(off.handle("POST", STATUS, _AUTH, b'{"request_id":"1"}').status, 200)
        self.assertEqual(self.send.call_args.kwargs["url"], cfg.primary_url + STATUS)
        self.app = off
        self.assertEqual(self.terminal("20").status, 200)
        self.assertEqual(self.terminal("1").status, 200)
        self.send.side_effect = _ack
        self.assertEqual(self.enqueue("22").status, 200)
        self.assertEqual(self.store.lookup("22"), "primary")


if __name__ == "__main__":
    unittest.main()
