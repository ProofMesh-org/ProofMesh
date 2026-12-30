#!/usr/bin/env python3
"""ProofMesh production PMEV grayscale verification router (`GRAYSCALE_CONTRACT v1`).

Drop-in stdlib-only upgrade for `/opt/pmev-draft-router/router.py` supporting:
1. `POST /v1/enqueue-dag` -> `BETA_DAG_URL/v1/enqueue-dag` (SQLite WAL `backend='beta_dag'`).
2. `POST /v1/enqueue-lean` with `X-ProofMesh-Verifier-Channel: pmev` -> forced
   `BETA_URL/v1/enqueue-lean` (`backend='beta_lean'`); returns HTTP `503`
   (`pmev_grayscale_unavailable`) when unreachable instead of falling back to
   the 2 MiB `PRIMARY_URL`.
3. Ordinary default `lean4:l1-draft` (`<= 2 MiB`, no `pmev` header) -> prefers
   `BETA_URL/v1/enqueue-lean` when online and falls back seamlessly to
   `PRIMARY_URL/v1/enqueue-lean` when `BETA_URL` is offline.
4. Default formal jobs -> 100% `PRIMARY_URL`.
5. `POST /v1/status` -> routed by SQLite WAL `beta_routes(request_id, backend, created_at)`
   to `BETA_DAG_URL`, `BETA_URL`, or `PRIMARY_URL`.
"""

from __future__ import annotations

import dataclasses
import hmac
import http.client
import json
import logging
import os
import pathlib
import socket
import sqlite3
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

LOG = logging.getLogger("pmev_gray_router")

MAX_BODY_BYTES: int = 28 * 1024 * 1024  # 28 MiB
FORWARD_TIMEOUT_SECS: float = 45.0
DEFAULT_SINGLE_FILE_SOURCE_LIMIT: int = 2 * 1024 * 1024  # 2 MiB
DEFAULT_RETENTION_SECS: float = 14.0 * 86400.0
VERIFIER_CHANNEL_HEADER: str = "x-proofmesh-verifier-channel"

BACKEND_PRIMARY = "primary"
BACKEND_BETA_LEAN = "beta_lean"
BACKEND_BETA_DAG = "beta_dag"


def _env_first(*names: str, default: str = "") -> str:
    for name in names:
        val = os.environ.get(name)
        if val is not None and val.strip():
            return val.strip()
    return default


def _normalize_origin(raw: str) -> str:
    cleaned = raw.strip().rstrip("/")
    parsed = urllib.parse.urlsplit(cleaned)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError(f"invalid upstream URL: {raw!r}")
    return f"{parsed.scheme}://{parsed.netloc}"


def _parse_bind(bind_raw: str) -> tuple[str, int]:
    if ":" not in bind_raw:
        raise ValueError(f"invalid bind address {bind_raw!r}; expected HOST:PORT")
    host, port_str = bind_raw.rsplit(":", 1)
    host = host.strip()
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    port = int(port_str.strip())
    if not (0 <= port <= 65535):
        raise ValueError(f"invalid bind port {port}")
    return host, port


@dataclasses.dataclass(frozen=True)
class RouterConfig:
    bind_host: str = "127.0.0.1"
    bind_port: int = 18791
    db_path: str = "/var/lib/pmev-draft-router/routes.sqlite3"
    primary_url: str = "http://127.0.0.1:8791"
    beta_url: str = "http://10.99.0.2:28791"
    beta_dag_url: str = "http://10.99.0.2:28793"
    inbound_submit_token: str | None = None
    primary_submit_token: str | None = None
    beta_submit_token: str | None = None
    beta_dag_submit_token: str | None = None
    max_body_bytes: int = MAX_BODY_BYTES
    forward_timeout_secs: float = FORWARD_TIMEOUT_SECS
    retention_secs: float = DEFAULT_RETENTION_SECS

    @classmethod
    def from_env(cls) -> RouterConfig:
        bind_raw = _env_first("ROUTER_BIND", "DRAFT_ROUTER_BIND")
        if bind_raw:
            bind_host, bind_port = _parse_bind(bind_raw)
        else:
            bind_host = _env_first("ROUTER_HOST", "BIND_HOST", default="127.0.0.1")
            bind_port = int(_env_first("ROUTER_PORT", "BIND_PORT", default="18791"))

        db_path = _env_first(
            "ROUTER_DB_PATH",
            "STATE_DB_PATH",
            "DB_PATH",
            default="/var/lib/pmev-draft-router/routes.sqlite3",
        )
        primary_url = _normalize_origin(
            _env_first("PRIMARY_URL", "PRIMARY_VERIFIER_URL", default="http://127.0.0.1:8791")
        )
        beta_url = _normalize_origin(
            _env_first("BETA_URL", "PMEV_BETA_URL", default="http://10.99.0.2:28791")
        )
        beta_dag_url = _normalize_origin(
            _env_first("BETA_DAG_URL", "PMEV_BETA_DAG_URL", default="http://10.99.0.2:28793")
        )

        inbound_token = _env_first("ROUTER_SUBMIT_TOKEN") or None
        primary_token = _env_first("PRIMARY_SUBMIT_TOKEN") or None
        beta_token = _env_first("BETA_SUBMIT_TOKEN") or None
        beta_dag_token = _env_first("BETA_DAG_SUBMIT_TOKEN") or beta_token

        max_body = int(_env_first("ROUTER_MAX_BODY_BYTES", default=str(MAX_BODY_BYTES)))
        timeout = float(
            _env_first("ROUTER_FORWARD_TIMEOUT_SECS", default=str(FORWARD_TIMEOUT_SECS))
        )
        retention_days_raw = _env_first("ROUTER_RETENTION_DAYS")
        if retention_days_raw:
            retention_secs = float(retention_days_raw) * 86400.0
        else:
            retention_secs = float(
                _env_first("ROUTE_RETENTION_SECS", default=str(DEFAULT_RETENTION_SECS))
            )

        return cls(
            bind_host=bind_host,
            bind_port=bind_port,
            db_path=db_path,
            primary_url=primary_url,
            beta_url=beta_url,
            beta_dag_url=beta_dag_url,
            inbound_submit_token=inbound_token,
            primary_submit_token=primary_token,
            beta_submit_token=beta_token,
            beta_dag_submit_token=beta_dag_token,
            max_body_bytes=max_body,
            forward_timeout_secs=timeout,
            retention_secs=retention_secs,
        )


class RouteStore:
    """Thread-safe SQLite WAL route registry mapping `request_id -> backend`."""

    def __init__(self, db_path: str, retention_secs: float = DEFAULT_RETENTION_SECS) -> None:
        self._db_path = db_path
        self._retention_secs = retention_secs
        self._lock = threading.Lock()
        self._writes_since_gc = 0
        if db_path != ":memory:":
            parent = pathlib.Path(db_path).expanduser().resolve().parent
            parent.mkdir(parents=True, exist_ok=True)
        self._conn = sqlite3.connect(db_path, check_same_thread=False, isolation_level=None)
        self._init_schema()

    def _init_schema(self) -> None:
        with self._lock:
            self._conn.execute("PRAGMA journal_mode=WAL;")
            self._conn.execute("PRAGMA synchronous=NORMAL;")
            self._conn.execute("PRAGMA busy_timeout=5000;")
            self._conn.execute(
                """
                CREATE TABLE IF NOT EXISTS beta_routes (
                    request_id TEXT PRIMARY KEY,
                    backend TEXT NOT NULL DEFAULT 'beta_lean',
                    created_at REAL NOT NULL
                )
                """
            )
            cols = {
                row[1]
                for row in self._conn.execute("PRAGMA table_info(beta_routes)").fetchall()
            }
            if "backend" not in cols:
                self._conn.execute(
                    "ALTER TABLE beta_routes ADD COLUMN backend TEXT NOT NULL DEFAULT 'beta_lean'"
                )
            self._conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_beta_routes_created_at ON beta_routes (created_at)"
            )

    def record(self, request_id: str, backend: str, now: float | None = None) -> None:
        ts = time.time() if now is None else now
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO beta_routes (request_id, backend, created_at)
                VALUES (?, ?, ?)
                ON CONFLICT(request_id) DO UPDATE SET
                    backend = excluded.backend,
                    created_at = excluded.created_at
                """,
                (request_id, backend, ts),
            )
            self._writes_since_gc += 1
            if self._writes_since_gc >= 256 and self._retention_secs > 0:
                self._writes_since_gc = 0
                cutoff = ts - self._retention_secs
                self._conn.execute("DELETE FROM beta_routes WHERE created_at < ?", (cutoff,))

    def delete(self, request_id: str) -> None:
        with self._lock:
            self._conn.execute("DELETE FROM beta_routes WHERE request_id = ?", (request_id,))

    def lookup(self, request_id: str) -> str | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT backend FROM beta_routes WHERE request_id = ?",
                (request_id,),
            ).fetchone()
        if row is None:
            return None
        backend = str(row[0] or "").strip()
        if backend in ("beta", BACKEND_BETA_LEAN):
            return BACKEND_BETA_LEAN
        if backend == BACKEND_BETA_DAG:
            return BACKEND_BETA_DAG
        if backend == BACKEND_PRIMARY:
            return BACKEND_PRIMARY
        return BACKEND_BETA_LEAN

    def close(self) -> None:
        with self._lock:
            self._conn.close()


@dataclasses.dataclass
class UpstreamReply:
    status: int
    body: bytes
    content_type: str = "application/json; charset=utf-8"
    extra_headers: dict[str, str] = dataclasses.field(default_factory=dict)


class UpstreamUnreachableError(Exception):
    """Raised when an upstream verifier cannot be reached or times out."""

    def __init__(self, message: str, *, uncommitted: bool) -> None:
        super().__init__(message)
        self.uncommitted = uncommitted


def forward_http(
    method: str,
    url: str,
    body: bytes | None,
    auth_header: str | None,
    timeout_secs: float,
    extra_req_headers: dict[str, str] | None = None,
) -> UpstreamReply:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise UpstreamUnreachableError(f"invalid upstream URL: {url!r}", uncommitted=True)

    headers: dict[str, str] = {"Accept": "application/json"}
    if body is not None:
        headers["Content-Type"] = "application/json"
        headers["Content-Length"] = str(len(body))
    if auth_header:
        headers["Authorization"] = auth_header
    if extra_req_headers:
        headers.update(extra_req_headers)

    conn_cls = (
        http.client.HTTPSConnection
        if parsed.scheme == "https"
        else http.client.HTTPConnection
    )
    conn = conn_cls(parsed.hostname, parsed.port, timeout=timeout_secs)
    try:
        conn.connect()
    except (TimeoutError, socket.timeout, http.client.HTTPException, OSError) as exc:
        conn.close()
        # Connection establishment failed before a single HTTP byte was sent.
        raise UpstreamUnreachableError(str(exc), uncommitted=True) from exc

    target_path = parsed.path or "/"
    if parsed.query:
        target_path = f"{target_path}?{parsed.query}"
    try:
        conn.request(method, target_path, body=body, headers=headers)
        resp = conn.getresponse()
        resp_body = resp.read()
        ct = resp.getheader("Content-Type") or "application/json; charset=utf-8"
        forwarded_headers: dict[str, str] = {}
        kid = resp.getheader("x-pm-signature-kid")
        if kid:
            forwarded_headers["x-pm-signature-kid"] = kid
        return UpstreamReply(
            status=resp.status,
            body=resp_body,
            content_type=ct,
            extra_headers=forwarded_headers,
        )
    except (TimeoutError, socket.timeout, http.client.HTTPException, OSError) as exc:
        # Request bytes may already have been transmitted after `connect()`.
        raise UpstreamUnreachableError(str(exc), uncommitted=False) from exc
    finally:
        conn.close()


def _json_error_reply(
    status: int,
    error: str,
    detail: str | None = None,
    *,
    uncommitted: bool | None = None,
) -> UpstreamReply:
    payload: dict[str, Any] = {"error": error}
    if detail:
        payload["detail"] = detail
    if uncommitted is not None:
        payload["uncommitted"] = uncommitted
    return UpstreamReply(status=status, body=json.dumps(payload).encode("utf-8"))


def _reply_is_uncommitted_enqueue(reply: UpstreamReply) -> bool:
    if reply.status in (400, 401, 404, 413, 422):
        return True
    if reply.status == 503:
        try:
            parsed = json.loads(reply.body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return False
        return isinstance(parsed, dict) and parsed.get("uncommitted") is True
    return False


class PmevGrayRouterApp:
    """Pure routing state machine decoupled from socket accept loops for unit testing."""

    def __init__(self, config: RouterConfig, store: RouteStore) -> None:
        self.config = config
        self.store = store

    def _check_inbound_auth(self, incoming_auth: str | None) -> UpstreamReply | None:
        expected = self.config.inbound_submit_token
        if not expected:
            return None
        if not incoming_auth:
            return _json_error_reply(401, "unauthorized")
        parts = incoming_auth.split(" ", 1)
        if len(parts) != 2 or parts[0].lower() != "bearer":
            return _json_error_reply(401, "unauthorized")
        supplied = parts[1].strip()
        if not hmac.compare_digest(supplied.encode("utf-8"), expected.encode("utf-8")):
            return _json_error_reply(401, "unauthorized")
        return None

    def _upstream_auth(self, backend: str, incoming_auth: str | None) -> str | None:
        if backend == BACKEND_BETA_DAG:
            if self.config.beta_dag_submit_token:
                return f"Bearer {self.config.beta_dag_submit_token}"
            return incoming_auth
        if backend == BACKEND_BETA_LEAN:
            if self.config.beta_submit_token:
                return f"Bearer {self.config.beta_submit_token}"
            return incoming_auth
        if self.config.primary_submit_token:
            return f"Bearer {self.config.primary_submit_token}"
        return incoming_auth

    def _upstream_base_url(self, backend: str) -> str:
        if backend == BACKEND_BETA_DAG:
            return self.config.beta_dag_url
        if backend == BACKEND_BETA_LEAN:
            return self.config.beta_url
        return self.config.primary_url

    def handle(
        self,
        method: str,
        path: str,
        headers: dict[str, str],
        body: bytes,
    ) -> UpstreamReply:
        clean_path = urllib.parse.urlsplit(path).path
        lower_headers = {k.lower(): v.strip() for k, v in headers.items()}
        incoming_auth = headers.get("Authorization") or lower_headers.get("authorization")

        if clean_path == "/healthz":
            if method != "GET":
                return _json_error_reply(405, "method_not_allowed")
            return UpstreamReply(status=200, body=b'{"ok":true}')

        auth_err = self._check_inbound_auth(incoming_auth)
        if auth_err is not None:
            return auth_err

        if clean_path == "/v1/stats" and method == "GET":
            return self._forward_or_503(BACKEND_PRIMARY, "GET", "/v1/stats", None, incoming_auth)

        if method != "POST":
            return _json_error_reply(405, "method_not_allowed")

        if clean_path == "/v1/enqueue-dag":
            return self._handle_enqueue_dag(body, incoming_auth)
        if clean_path == "/v1/enqueue-lean":
            channel = lower_headers.get(VERIFIER_CHANNEL_HEADER, "").lower()
            return self._handle_enqueue_lean(body, incoming_auth, channel)
        if clean_path == "/v1/status":
            return self._handle_status(body, incoming_auth)
        if clean_path in ("/v1/enqueue", "/v1/enqueue-runner"):
            return self._forward_or_503(BACKEND_PRIMARY, "POST", clean_path, body, incoming_auth)

        return _json_error_reply(404, "not_found")

    def _forward_or_503(
        self,
        backend: str,
        method: str,
        path: str,
        body: bytes | None,
        incoming_auth: str | None,
        grayscale_only: bool = False,
        extra_headers: dict[str, str] | None = None,
    ) -> UpstreamReply:
        url = f"{self._upstream_base_url(backend)}{path}"
        auth = self._upstream_auth(backend, incoming_auth)
        try:
            reply = forward_http(
                method=method,
                url=url,
                body=body,
                auth_header=auth,
                timeout_secs=self.config.forward_timeout_secs,
                extra_req_headers=extra_headers,
            )
            if grayscale_only and reply.status == 503 and path in (
                "/v1/enqueue-dag",
                "/v1/enqueue-lean",
            ):
                # Direct 503 from `pmev-server` (`ApiError::BUSY` / `store_error`)
                # means the request was rejected before SQLite persistence.
                return _json_error_reply(
                    503,
                    "pmev_grayscale_unavailable",
                    f"{backend} upstream busy or unavailable (HTTP 503)",
                    uncommitted=True,
                )
            if grayscale_only and reply.status in (502, 504):
                return _json_error_reply(
                    503,
                    "pmev_grayscale_unavailable",
                    f"{backend} upstream returned HTTP {reply.status}",
                    uncommitted=False,
                )
            return reply
        except UpstreamUnreachableError as exc:
            error_code = (
                "pmev_grayscale_unavailable" if grayscale_only else "upstream_unavailable"
            )
            LOG.warning(
                "upstream %s (%s) unreachable (uncommitted=%s): %s",
                backend,
                path,
                exc.uncommitted,
                exc,
            )
            detail = (
                f"{backend} upstream unavailable"
                if exc.uncommitted
                else f"{backend} upstream timed out or closed after send"
            )
            return _json_error_reply(
                503,
                error_code,
                detail,
                uncommitted=exc.uncommitted if grayscale_only else None,
            )

    def _extract_request_envelope(self, body: bytes) -> tuple[dict[str, Any] | None, str | None]:
        try:
            parsed = json.loads(body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return None, None
        if not isinstance(parsed, dict):
            return None, None
        req = parsed.get("request")
        if isinstance(req, dict):
            req_id = req.get("request_id")
            if isinstance(req_id, str) and req_id.strip():
                return parsed, req_id.strip()
        return parsed, None

    def _handle_enqueue_dag(self, body: bytes, incoming_auth: str | None) -> UpstreamReply:
        _, req_id = self._extract_request_envelope(body)
        if not req_id:
            return _json_error_reply(400, "invalid_request", "missing request.request_id")

        prior = self.store.lookup(req_id)
        self.store.record(req_id, BACKEND_BETA_DAG)
        reply = self._forward_or_503(
            BACKEND_BETA_DAG,
            "POST",
            "/v1/enqueue-dag",
            body,
            incoming_auth,
            grayscale_only=True,
            extra_headers={"X-ProofMesh-Verifier-Channel": "pmev"},
        )
        if prior is None and _reply_is_uncommitted_enqueue(reply):
            self.store.delete(req_id)
        return reply

    def _handle_enqueue_lean(
        self,
        body: bytes,
        incoming_auth: str | None,
        verifier_channel: str,
    ) -> UpstreamReply:
        parsed, req_id = self._extract_request_envelope(body)
        if parsed is None or not req_id:
            return _json_error_reply(400, "invalid_request", "missing request.request_id")

        # Rule 2: Explicit `X-ProofMesh-Verifier-Channel: pmev` -> forced BETA_URL,
        # NEVER falling back to 2 MiB PRIMARY_URL when BETA_URL is unreachable.
        if verifier_channel == "pmev":
            prior = self.store.lookup(req_id)
            self.store.record(req_id, BACKEND_BETA_LEAN)
            reply = self._forward_or_503(
                BACKEND_BETA_LEAN,
                "POST",
                "/v1/enqueue-lean",
                body,
                incoming_auth,
                grayscale_only=True,
                extra_headers={"X-ProofMesh-Verifier-Channel": "pmev"},
            )
            if prior is None and _reply_is_uncommitted_enqueue(reply):
                self.store.delete(req_id)
            return reply

        req_obj = parsed.get("request")
        capability = req_obj.get("capability") if isinstance(req_obj, dict) else None
        source = parsed.get("source")
        source_bytes = len(source.encode("utf-8")) if isinstance(source, str) else len(body)

        # Rule 3: Ordinary default `lean4:l1-draft` (<= 2 MiB) tries BETA_URL first
        # and falls back seamlessly to PRIMARY_URL when BETA_URL is offline/5xx.
        if capability == "lean4:l1-draft" and source_bytes <= DEFAULT_SINGLE_FILE_SOURCE_LIMIT:
            url = f"{self.config.beta_url}/v1/enqueue-lean"
            beta_auth = self._upstream_auth(BACKEND_BETA_LEAN, incoming_auth)
            try:
                beta_reply = forward_http(
                    method="POST",
                    url=url,
                    body=body,
                    auth_header=beta_auth,
                    timeout_secs=self.config.forward_timeout_secs,
                )
                if 200 <= beta_reply.status < 300 or beta_reply.status in (400, 409, 413, 422):
                    if 200 <= beta_reply.status < 300 or beta_reply.status == 409:
                        self.store.record(req_id, BACKEND_BETA_LEAN)
                    return beta_reply
                LOG.warning(
                    "BETA_URL returned HTTP %s for default draft %s; falling back to PRIMARY_URL",
                    beta_reply.status,
                    req_id,
                )
            except UpstreamUnreachableError as exc:
                LOG.info(
                    "BETA_URL offline for default draft %s (%s); falling back to PRIMARY_URL",
                    req_id,
                    exc,
                )
            self.store.delete(req_id)
            return self._forward_or_503(
                BACKEND_PRIMARY,
                "POST",
                "/v1/enqueue-lean",
                body,
                incoming_auth,
            )

        # Rule 4: Default formal jobs (and any non-pmev non-draft jobs) 100% go to PRIMARY_URL.
        return self._forward_or_503(
            BACKEND_PRIMARY,
            "POST",
            "/v1/enqueue-lean",
            body,
            incoming_auth,
        )

    def _handle_status(self, body: bytes, incoming_auth: str | None) -> UpstreamReply:
        try:
            parsed = json.loads(body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return _json_error_reply(400, "invalid_request", "invalid status JSON")
        if not isinstance(parsed, dict):
            return _json_error_reply(400, "invalid_request", "invalid status JSON")
        req_id = parsed.get("request_id")
        if not isinstance(req_id, str) or not req_id.strip():
            return _json_error_reply(400, "invalid_request", "missing request_id")
        req_id = req_id.strip()

        backend = self.store.lookup(req_id) or BACKEND_PRIMARY
        grayscale_only = backend in (BACKEND_BETA_LEAN, BACKEND_BETA_DAG)
        return self._forward_or_503(
            backend,
            "POST",
            "/v1/status",
            body,
            incoming_auth,
            grayscale_only=grayscale_only,
        )


class PmevGrayHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, server_address: tuple[str, int], app: PmevGrayRouterApp) -> None:
        self.app = app
        super().__init__(server_address, PmevGrayRequestHandler)


class PmevGrayRequestHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: Any) -> None:
        LOG.info("%s - %s", self.address_string(), fmt % args)

    def _read_bounded_body(self) -> bytes | None:
        max_bytes = self.server.app.config.max_body_bytes  # type: ignore[attr-defined]
        te = self.headers.get("Transfer-Encoding")
        if te and te.strip().lower() != "identity":
            self._send_reply(_json_error_reply(411, "length_required", "Content-Length required"))
            return None

        raw_len = self.headers.get("Content-Length")
        if raw_len is None:
            return b""
        try:
            content_len = int(raw_len.strip())
        except ValueError:
            self._send_reply(_json_error_reply(400, "invalid_content_length"))
            return None
        if content_len < 0:
            self._send_reply(_json_error_reply(400, "invalid_content_length"))
            return None
        if content_len > max_bytes:
            # Close connection without draining unbounded megabytes.
            self.close_connection = True
            self._send_reply(
                _json_error_reply(
                    413,
                    "payload_too_large",
                    f"request body ({content_len} bytes) exceeds {max_bytes} byte limit",
                )
            )
            return None

        remaining = content_len
        chunks: list[bytes] = []
        while remaining > 0:
            chunk = self.rfile.read(min(remaining, 65536))
            if not chunk:
                break
            chunks.append(chunk)
            remaining -= len(chunk)
        data = b"".join(chunks)
        if len(data) != content_len:
            self.close_connection = True
            self._send_reply(_json_error_reply(400, "truncated_body"))
            return None
        return data

    def _send_reply(self, reply: UpstreamReply) -> None:
        self.send_response(reply.status)
        self.send_header("Content-Type", reply.content_type)
        self.send_header("Content-Length", str(len(reply.body)))
        self.send_header("Cache-Control", "no-store")
        for k, v in reply.extra_headers.items():
            self.send_header(k, v)
        if self.close_connection:
            self.send_header("Connection", "close")
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(reply.body)

    def _dispatch(self) -> None:
        body = self._read_bounded_body()
        if body is None:
            return
        hdrs = {k: v for k, v in self.headers.items()}
        reply = self.server.app.handle(self.command, self.path, hdrs, body)  # type: ignore[attr-defined]
        self._send_reply(reply)

    def do_GET(self) -> None:  # noqa: N802
        self._dispatch()

    def do_POST(self) -> None:  # noqa: N802
        self._dispatch()

    def do_PUT(self) -> None:  # noqa: N802
        self._dispatch()

    def do_DELETE(self) -> None:  # noqa: N802
        self._dispatch()


def main(argv: list[str] | None = None) -> int:
    _ = argv
    logging.basicConfig(
        level=os.environ.get("ROUTER_LOG_LEVEL", "INFO").upper(),
        format="%(asctime)s %(levelname)s %(name)s: %(message)s",
    )
    config = RouterConfig.from_env()
    store = RouteStore(config.db_path, retention_secs=config.retention_secs)
    app = PmevGrayRouterApp(config, store)
    server = PmevGrayHTTPServer((config.bind_host, config.bind_port), app)
    LOG.info(
        "pmev_gray_router listening on %s:%d (primary=%s, beta=%s, beta_dag=%s, max_body=%d, timeout=%.1fs)",
        config.bind_host,
        config.bind_port,
        config.primary_url,
        config.beta_url,
        config.beta_dag_url,
        config.max_body_bytes,
        config.forward_timeout_secs,
    )
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        LOG.info("shutting down pmev_gray_router")
    finally:
        server.server_close()
        store.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
