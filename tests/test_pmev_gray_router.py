"""Unit and HTTP integration tests for `deploy/production/pmev_gray_router.py`.

Compatible with both `pytest -q` and stdlib `python3 -m unittest` so pre-release
verification works identically in Python-minimal staging containers.
"""

from __future__ import annotations

import importlib.util
import json
import pathlib
import sqlite3
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
ROUTER_PATH = REPO_ROOT / "deploy" / "production" / "pmev_gray_router.py"

_SPEC = importlib.util.spec_from_file_location("pmev_gray_router", ROUTER_PATH)
assert _SPEC is not None and _SPEC.loader is not None
router_mod = importlib.util.module_from_spec(_SPEC)
sys.modules["pmev_gray_router"] = router_mod
_SPEC.loader.exec_module(router_mod)


class MockVerifierServer:
    """In-memory mock verifier capturing requests for PRIMARY, BETA, or BETA_DAG."""

    def __init__(self, label: str) -> None:
        self.label = label
        self.requests: list[dict[str, Any]] = []
        self.fail_status: int | None = None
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
                            "body": parsed,
                            "raw_len": len(raw),
                        }
                    )
                    forced = outer.fail_status

                if forced is not None:
                    self._reply(forced, {"error": f"{outer.label}_forced_{forced}"})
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
                data = json.dumps(payload).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                if extra_headers:
                    for k, v in extra_headers.items():
                        self.send_header(k, v)
                self.end_headers()
                self.wfile.write(data)

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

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
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            body = json.loads(resp.read().decode("utf-8"))
            return resp.status, body, {k.lower(): v for k, v in resp.headers.items()}
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8")
        body = json.loads(raw) if raw else {}
        hdr_map = {k.lower(): v for k, v in exc.headers.items()} if exc.headers else {}
        return exc.code, body, hdr_map


def _sample_lean_body(request_id: str, capability: str = "lean4:l1", source: str = "theorem t : True := trivial\n") -> bytes:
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
                "content_sha256": "a" * 64,
            },
            "source": source,
            "signatures": ["theorem t : True"],
        }
    ).encode("utf-8")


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
        self.http_thread = threading.Thread(target=self.http_server.serve_forever, daemon=True)
        self.http_thread.start()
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
        self.assertIsNone(self.store.lookup("pmjob-pmev-large-2"))
        self.assertEqual(len(self.primary.requests), 0)

    def test_f07_uncommitted_vs_read_timeout_route_cleanup(self) -> None:
        # 1) Upstream explicitly returns HTTP 503 (e.g. `ApiError::BUSY` before storing):
        #    router normalizes to `503 pmev_grayscale_unavailable` with `uncommitted=True`
        #    and removes the newly recorded `beta_routes` entry.
        self.beta_dag.fail_status = 503
        st_busy, b_busy, _ = _http_post(
            f"{self.router_url}/v1/enqueue-dag",
            _sample_dag_body("pmjob-dag-busy-503"),
            headers=self.auth_hdr,
        )
        self.beta_dag.fail_status = None
        self.assertEqual(st_busy, 503)
        self.assertEqual(b_busy["error"], "pmev_grayscale_unavailable")
        self.assertIs(b_busy["uncommitted"], True)
        self.assertIsNone(self.store.lookup("pmjob-dag-busy-503"))

        # 2) Connect refused (`BETA_DAG_URL` closed): `uncommitted=True` and route deleted.
        self.beta_dag.close()
        st_conn, b_conn, _ = _http_post(
            f"{self.router_url}/v1/enqueue-dag",
            _sample_dag_body("pmjob-dag-conn-refused"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st_conn, 503)
        self.assertEqual(b_conn["error"], "pmev_grayscale_unavailable")
        self.assertIs(b_conn["uncommitted"], True)
        self.assertIsNone(self.store.lookup("pmjob-dag-conn-refused"))

        # 3) Post-connect read timeout (body already transmitted over TCP, response hangs):
        #    `uncommitted=False` and `beta_routes` MUST retain `beta_dag` for reconciliation!
        release_event = threading.Event()

        class StallingHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length", "0"))
                if length > 0:
                    _ = self.rfile.read(length)
                release_event.wait(timeout=2.0)

        stall_srv = ThreadingHTTPServer(("127.0.0.1", 0), StallingHandler)
        stall_thread = threading.Thread(target=stall_srv.serve_forever, daemon=True)
        stall_thread.start()
        stall_host, stall_port = stall_srv.server_address[:2]
        fast_cfg = router_mod.RouterConfig(
            bind_host="127.0.0.1",
            bind_port=0,
            db_path=":memory:",
            primary_url=self.primary.url,
            beta_url=self.beta.url,
            beta_dag_url=f"http://{stall_host}:{stall_port}",
            forward_timeout_secs=0.35,
        )
        fast_store = router_mod.RouteStore(":memory:")
        fast_app = router_mod.PmevGrayRouterApp(fast_cfg, fast_store)
        try:
            reply = fast_app.handle(
                "POST",
                "/v1/enqueue-dag",
                {},
                _sample_dag_body("pmjob-dag-read-timeout"),
            )
            self.assertEqual(reply.status, 503)
            parsed = json.loads(reply.body.decode("utf-8"))
            self.assertEqual(parsed["error"], "pmev_grayscale_unavailable")
            self.assertIs(parsed["uncommitted"], False)
            self.assertEqual(
                fast_store.lookup("pmjob-dag-read-timeout"),
                router_mod.BACKEND_BETA_DAG,
            )
        finally:
            release_event.set()
            stall_srv.shutdown()
            stall_srv.server_close()
            stall_thread.join(timeout=3.0)
            fast_store.close()

    def test_rule3_and_rule4_default_draft_fallback_and_formal_primary_routing(self) -> None:
        # 1) Default formal job -> 100% PRIMARY_URL.
        st1, b1, _ = _http_post(
            f"{self.router_url}/v1/enqueue-lean",
            _sample_lean_body("pmjob-formal-1", "lean4:l1"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st1, 200)
        self.assertEqual(b1["handled_by"], "primary")
        self.assertIsNone(self.store.lookup("pmjob-formal-1"))

        # 2) Default <= 2 MiB draft with BETA online -> BETA_URL + SQLite beta_lean.
        st2, b2, _ = _http_post(
            f"{self.router_url}/v1/enqueue-lean",
            _sample_lean_body("pmjob-draft-online", "lean4:l1-draft"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st2, 200)
        self.assertEqual(b2["handled_by"], "beta_lean")
        self.assertEqual(self.store.lookup("pmjob-draft-online"), "beta_lean")

        st_poll_beta, b_poll_beta, _ = _http_post(
            f"{self.router_url}/v1/status",
            json.dumps({"request_id": "pmjob-draft-online"}).encode("utf-8"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st_poll_beta, 200)
        self.assertEqual(b_poll_beta["handled_by"], "beta_lean")

        # 3) Default <= 2 MiB draft with BETA offline -> seamless fallback to PRIMARY_URL.
        self.beta.close()
        st3, b3, _ = _http_post(
            f"{self.router_url}/v1/enqueue-lean",
            _sample_lean_body("pmjob-draft-fallback", "lean4:l1-draft"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st3, 200)
        self.assertEqual(b3["handled_by"], "primary")
        self.assertIsNone(self.store.lookup("pmjob-draft-fallback"))

        st_poll_pri, b_poll_pri, _ = _http_post(
            f"{self.router_url}/v1/status",
            json.dumps({"request_id": "pmjob-draft-fallback"}).encode("utf-8"),
            headers=self.auth_hdr,
        )
        self.assertEqual(st_poll_pri, 200)
        self.assertEqual(b_poll_pri["handled_by"], "primary")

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
        t = threading.Thread(target=small_srv.serve_forever, daemon=True)
        t.start()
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


if __name__ == "__main__":
    unittest.main()
