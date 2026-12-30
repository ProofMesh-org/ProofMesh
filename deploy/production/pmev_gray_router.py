#!/usr/bin/env python3
"""ProofMesh PMEV verification router.

All default jobs stay on PRIMARY_URL. Explicit PMEV single-file and DAG
submissions are pinned to BETA_URL and BETA_DAG_URL respectively. Every
writer must use the same SQLite file. Retain it across restarts, including
when disabling new admissions. An uncertain send permits status queries
only, even if the upstream returns 404.

Before upgrading, stop all old writers and reconcile/import historical
owners (including primary IDs absent from the old table) from authoritative
Host records. Quarantine unresolved IDs before admitting new work. Database
guards cannot stop old code that sends first and only then records a route.
Pin the direct upstreams to the reviewed PMV and PMEV enqueue protocols.
Proxies must never synthesize verifier queue-capacity errors.
"""

from __future__ import annotations

import dataclasses
import hashlib
import hmac
import http.client
import json
import logging
import os
import pathlib
import re
import socket
import sqlite3
import sys
import threading
import time
import urllib.parse
from collections.abc import Callable
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

LOG = logging.getLogger("pmev_gray_router")

MAX_BODY_BYTES: int = 28 * 1024 * 1024  # 28 MiB
FORWARD_TIMEOUT_SECS: float = 45.0
DEFAULT_SINGLE_FILE_SOURCE_LIMIT: int = 2 * 1024 * 1024  # 2 MiB
DEFAULT_LEAN_BODY_LIMIT: int = 2_621_440  # Host/PMV MAX_LEAN_PAYLOAD_BYTES
PMEV_SINGLE_FILE_SOURCE_LIMIT: int = 8 * 1024 * 1024
PMEV_LEAN_BODY_LIMIT: int = 12 * 1024 * 1024
PMEV_DAG_BODY_LIMIT: int = 24 * 1024 * 1024
DEFAULT_RETENTION_SECS: float = 14.0 * 86400.0
VERIFIER_CHANNEL_HEADER: str = "x-proofmesh-verifier-channel"
VERIFIER_RESUME_HEADER: str = "x-proofmesh-verifier-resume"
APPROVAL_ID = re.compile(
    r"(?:pmreplan-[0-9a-f]{64}|merge-[0-9]+-[0-9]+-[0-9a-f]{32}|closure-[0-9]+-[0-9a-f]{40})-[0-9]+"
)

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


@dataclasses.dataclass(frozen=True)
class Route:
    backend: str
    binding: str | None  # Historical rows have no digest and are query-only.
    phase: str


class RouteStore:
    """One durable send claim per request ID across threads and local processes."""

    def __init__(self, db_path: str, retention_secs: float = DEFAULT_RETENTION_SECS) -> None:
        # Retain the old configuration API. Age alone cannot establish that a
        # job is terminal or that its ID may safely be used for another send.
        self._lock = threading.Lock()
        if db_path != ":memory:":
            parent = pathlib.Path(db_path).expanduser().resolve().parent
            parent.mkdir(parents=True, exist_ok=True)
        self._conn = sqlite3.connect(db_path, check_same_thread=False, isolation_level=None)
        try:
            # Setting journal_mode on a new file can return SQLITE_BUSY
            # immediately even with a busy timeout configured.
            deadline = time.monotonic() + 5
            while True:
                try:
                    self._init_schema()
                    break
                except sqlite3.OperationalError as exc:
                    code = getattr(exc, "sqlite_errorcode", 0) & 0xFF
                    if code not in (sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED):
                        raise
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(0.025)
        except Exception:
            self._conn.close()
            raise

    def _init_schema(self) -> None:
        with self._lock, self._conn:
            self._conn.execute("PRAGMA journal_mode=WAL;")
            self._conn.execute("PRAGMA synchronous=FULL;")
            self._conn.execute("PRAGMA busy_timeout=5000;")
            self._conn.execute("BEGIN IMMEDIATE")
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
            if "binding" not in cols:
                self._conn.execute("ALTER TABLE beta_routes ADD COLUMN binding TEXT")
            if "phase" not in cols:
                self._conn.execute(
                    "ALTER TABLE beta_routes ADD COLUMN phase TEXT NOT NULL DEFAULT 'pending'"
                )
            self._conn.execute(
                "CREATE INDEX IF NOT EXISTS idx_beta_routes_created_at ON beta_routes (created_at)"
            )
            # Reject the legacy UPSERT and age-based garbage collection.
            self._conn.execute(
                """CREATE TRIGGER IF NOT EXISTS guard_route_identity
                   BEFORE UPDATE OF request_id, binding, created_at ON beta_routes
                   BEGIN SELECT RAISE(ABORT, 'immutable route identity'); END"""
            )
            self._conn.execute(
                """CREATE TRIGGER IF NOT EXISTS guard_route_removal
                   BEFORE DELETE ON beta_routes WHEN OLD.phase NOT IN ('probing', 'probe_failed')
                   BEGIN SELECT RAISE(ABORT, 'cannot delete a route'); END"""
            )

    def record(self, request_id: str, backend: str, now: float | None = None) -> None:
        """Import a legacy route without overwriting an existing assignment."""
        ts = time.time() if now is None else now
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO beta_routes (request_id, backend, created_at)
                VALUES (?, ?, ?)
                ON CONFLICT(request_id) DO NOTHING
                """,
                (request_id, backend, ts),
            )

    def _read(self, request_id: str) -> Route | None:
        row = self._conn.execute(
            "SELECT backend, binding, phase FROM beta_routes WHERE request_id = ?",
            (request_id,),
        ).fetchone()
        if row is None:
            return None
        backend, binding, phase = row
        if backend == "beta":
            backend = BACKEND_BETA_LEAN
        if backend not in (BACKEND_PRIMARY, BACKEND_BETA_LEAN, BACKEND_BETA_DAG):
            raise sqlite3.DatabaseError("unrecognized route backend")
        return Route(backend, binding, phase)

    def get(self, request_id: str) -> Route | None:
        with self._lock:
            return self._read(request_id)

    def lookup(self, request_id: str) -> str | None:
        route = self.get(request_id)
        return route.backend if route else None

    def begin_status(self, request_id: str, timeout_secs: float) -> tuple[Route | None, float | None]:
        """Serialize first lookups without holding a DB lock over the network."""
        deadline = time.monotonic() + timeout_secs
        while True:
            with self._lock, self._conn:
                prior = self._read(request_id)
                if prior and prior.phase not in ("probing", "probe_failed"):
                    return prior, None

                self._conn.execute("BEGIN IMMEDIATE")
                now = time.time()
                # Only a read-only probe can expire after a process crash.
                # No send claim can be released by time or a failed lookup.
                if prior:
                    self._conn.execute(
                        """DELETE FROM beta_routes WHERE request_id = ? AND
                           (phase = 'probe_failed' OR (phase = 'probing' AND created_at < ?))""",
                        (request_id, now - max(60, 2 * timeout_secs)),
                    )
                created = self._conn.execute(
                    """INSERT INTO beta_routes (request_id, backend, created_at, phase)
                       VALUES (?, ?, ?, 'probing') ON CONFLICT(request_id) DO NOTHING""",
                    (request_id, BACKEND_PRIMARY, now),
                )
                if created.rowcount == 1:
                    return None, now
            if time.monotonic() >= deadline:
                return None, None
            time.sleep(0.025)

    def finish_status(self, request_id: str, started_at: float, status: int) -> bool:
        # New resumable approvals probe before they submit. Only a positive
        # primary observation creates a historical, query-only assignment.
        if status == 404:
            sql = "DELETE FROM beta_routes"
        elif status == 200:
            sql = "UPDATE beta_routes SET phase = 'pending'"
        else:
            sql = "UPDATE beta_routes SET phase = 'probe_failed'"
        with self._lock:
            return self._conn.execute(
                sql + " WHERE request_id = ? AND phase = 'probing' AND created_at = ?",
                (request_id, started_at),
            ).rowcount == 1

    def claim(
        self, request_id: str, binding: str, select_backend: Callable[[], str]
    ) -> tuple[Route, bool]:
        """Commit the unique right to send before doing any network I/O."""
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            prior = self._read(request_id)
            if prior is not None:
                # Only exact primary bindings explicitly left retryable
                # after a connection failure may acquire a new send claim.
                if (
                    prior.binding == binding
                    and prior.backend == BACKEND_PRIMARY
                    and prior.phase in ("retryable", "retryable_sync")
                ):
                    self._conn.execute(
                        "UPDATE beta_routes SET phase = 'pending' WHERE request_id = ?",
                        (request_id,),
                    )
                    return Route(BACKEND_PRIMARY, binding, "pending"), True
                return prior, False
            route = Route(select_backend(), binding, "pending")
            self._conn.execute(
                """INSERT INTO beta_routes (request_id, backend, created_at, binding, phase)
                   VALUES (?, ?, ?, ?, ?)""",
                (request_id, route.backend, time.time(), binding, route.phase),
            )
            return route, True

    def transition(self, request_id: str, owner: Route, *, phase: str) -> Route:
        """Only the original sender may finalize or transfer its pending claim."""
        if phase == "fallback" and owner.backend == BACKEND_BETA_LEAN:
            updated = Route(BACKEND_PRIMARY, owner.binding, "pending")
        elif phase in ("accepted", "unsent", "retryable", "retryable_sync"):
            updated = Route(owner.backend, owner.binding, phase)
        else:
            raise ValueError("invalid route transition")
        with self._lock:
            result = self._conn.execute(
                """UPDATE beta_routes SET backend = ?, phase = ?
                   WHERE request_id = ? AND binding = ? AND backend = ? AND phase = 'pending'""",
                (updated.backend, updated.phase, request_id, owner.binding, owner.backend),
            )
            if result.rowcount != 1:
                raise sqlite3.DatabaseError("lost send claim")
        return updated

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
        # Never synthesize an upstream JSON type for a capacity response.
        ct = resp.getheader("Content-Type") or "application/octet-stream"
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
    request_id: str | None = None,
) -> UpstreamReply:
    payload: dict[str, Any] = {"error": error}
    if detail:
        payload["detail"] = detail
    if uncommitted is not None:
        payload["uncommitted"] = uncommitted
    if request_id is not None:
        payload["request_id"] = request_id
    return UpstreamReply(status=status, body=json.dumps(payload).encode("utf-8"))


def _unavailable(backend: str, request_id: str, *, unsent: bool = False) -> UpstreamReply:
    error = "upstream_unavailable" if backend == BACKEND_PRIMARY else "pmev_grayscale_unavailable"
    return _json_error_reply(503, error, uncommitted=unsent, request_id=request_id)


def _json_object(body: bytes) -> dict[str, Any]:
    def unique(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        obj = dict(pairs)
        if len(obj) != len(pairs):
            raise ValueError("duplicate JSON key")
        return obj

    def invalid_constant(_: str) -> None:
        raise ValueError("invalid JSON number")

    parsed = json.loads(
        body.decode("utf-8"), object_pairs_hook=unique, parse_constant=invalid_constant
    )
    if not isinstance(parsed, dict):
        raise ValueError("expected JSON object")
    return parsed


def _binding(path: str, channel: str, payload: dict[str, Any], resume: bool) -> str:
    # Include fields outside the envelope but never store source or credentials.
    canonical = json.dumps(
        [1, path, channel, payload, "resume-primary"] if resume else [1, path, channel, payload],
        sort_keys=True,
        ensure_ascii=False,
        separators=(",", ":"),
        allow_nan=False,
    ).encode("utf-8")
    return hashlib.sha256(canonical).hexdigest()


def _is_shared_draft(payload: dict[str, Any]) -> bool:
    """Keep protocol extensions outside the common PMV/PMEV draft subset."""
    req = payload["request"]
    identifiers = {
        "request_id", "project_id", "bench_id", "manifest_version", "work_id",
        "delivery_id", "capability", "environment_id",
    }
    fields = {
        "request", "source", "signatures", "allowed_imports", "required_modules",
        "target_module", "allow_sorry", "submitter_member_id",
    }
    if not (
        payload.keys() <= fields
        and req.keys() == identifiers | {"schema_version", "work_version", "content_sha256"}
        and req["capability"] == "lean4:l1-draft"
        and type(req["schema_version"]) is int
        and req["schema_version"] == 1
        and type(req["work_version"]) is int
        and 0 < req["work_version"] < 2**64
        and all(
            isinstance(req[k], str) and re.fullmatch(r"[0-9A-Za-z:_.-]{1,128}", req[k])
            for k in identifiers
        )
    ):
        return False

    def module(name: Any) -> bool:
        return (
            isinstance(name, str) and len(name) <= 256
            and all(re.fullmatch(r"[A-Za-z][A-Za-z0-9_]*", part) for part in name.split("."))
        )

    source = payload.get("source")
    signatures = payload.get("signatures")
    imports = payload.get("allowed_imports", [])
    target = payload.get("target_module")
    member = payload.get("submitter_member_id")
    return (
        isinstance(source, str) and bool(source) and "\0" not in source
        and hashlib.sha256(source.encode()).hexdigest() == req["content_sha256"]
        and isinstance(signatures, list) and 1 <= len(signatures) <= 128
        and all(
            isinstance(s, str) and s.strip() and "\0" not in s and len(s.encode()) <= 16_384
            for s in signatures
        )
        and isinstance(payload.get("allow_sorry", False), bool)
        and payload.get("required_modules", []) == []
        and (target is None or module(target))
        and isinstance(imports, list) and len(imports) <= 256 and all(map(module, imports))
        and (
            member is None or (isinstance(member, str) and bool(re.fullmatch(r"[!-~]{1,64}", member)))
        )
    )


class PmevGrayRouterApp:
    """Pure routing state machine decoupled from socket accept loops for unit testing."""

    def __init__(
        self,
        config: RouterConfig,
        store: RouteStore,
        *,
        admit_draft: Callable[[dict[str, Any]], bool] | None = None,
    ) -> None:
        self.config = config
        self.store = store
        # The production entry point deliberately supplies no policy. A test
        # policy must use a local snapshot only, without any blocking I/O.
        self.admit_draft = admit_draft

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
            try:
                return self._forward(BACKEND_PRIMARY, "GET", clean_path, None, incoming_auth)
            except UpstreamUnreachableError:
                return _json_error_reply(503, "upstream_unavailable")

        if method != "POST":
            return _json_error_reply(405, "method_not_allowed")

        if clean_path not in (
            "/v1/enqueue", "/v1/enqueue-runner", "/v1/enqueue-lean", "/v1/enqueue-dag",
            "/v1/status",
        ):
            return _json_error_reply(404, "not_found")

        channel = lower_headers.get(VERIFIER_CHANNEL_HEADER, "").lower()
        if channel not in ("", "default", "pmev"):
            return _json_error_reply(400, "invalid_channel")
        if clean_path == "/v1/enqueue-dag":
            if channel == "default":
                return _json_error_reply(400, "invalid_channel")
            channel = "pmev"
        if channel == "pmev" and clean_path in ("/v1/enqueue", "/v1/enqueue-runner"):
            return _json_error_reply(400, "invalid_channel")
        channel = channel or "default"
        if clean_path == "/v1/enqueue-dag" and len(body) > PMEV_DAG_BODY_LIMIT:
            return _json_error_reply(413, "payload_too_large")
        if clean_path == "/v1/enqueue-lean":
            wire_limit = PMEV_LEAN_BODY_LIMIT if channel == "pmev" else DEFAULT_LEAN_BODY_LIMIT
            if len(body) > wire_limit:
                return _json_error_reply(413, "payload_too_large")

        try:
            parsed = _json_object(body)
            req = parsed if clean_path in ("/v1/status", "/v1/enqueue") else parsed.get("request")
            req_id = req.get("request_id") if isinstance(req, dict) else None
            if not isinstance(req_id, str) or not req_id or req_id.strip() != req_id:
                return _json_error_reply(400, "invalid_request", "invalid request_id")
            req_id.encode("utf-8")
            # Synchronous approval and asynchronous replan reservations can
            # use the same ID format. Only the Host can opt a synchronous
            # invocation into same-center retries, on its first submission.
            resume = VERIFIER_RESUME_HEADER in lower_headers
            if resume and not (
                lower_headers[VERIFIER_RESUME_HEADER] == "primary"
                and channel == "default"
                and clean_path in ("/v1/enqueue", "/v1/enqueue-lean")
                and APPROVAL_ID.fullmatch(req_id)
                and req.get("delivery_id") == req_id
                and req.get("capability") in ("lean4:l1", "lean4:l1-glue", "lean4:closure-v1")
                and parsed.get("allow_sorry", False) is False
            ):
                return _json_error_reply(400, "invalid_resume_policy")
            if clean_path == "/v1/enqueue-lean":
                limit = (
                    PMEV_SINGLE_FILE_SOURCE_LIMIT
                    if channel == "pmev" else DEFAULT_SINGLE_FILE_SOURCE_LIMIT
                )
                source = parsed.get("source")
                if isinstance(source, str) and len(source.encode("utf-8")) > limit:
                    return _json_error_reply(413, "payload_too_large")
            if clean_path != "/v1/status":
                binding = _binding(clean_path, channel, parsed, resume)
        except (ValueError, RecursionError):
            return _json_error_reply(400, "invalid_request")

        try:
            if clean_path == "/v1/status":
                return self._handle_status(req_id, body, incoming_auth)
            return self._enqueue(
                clean_path, channel, req_id, binding, parsed, body, incoming_auth, resume=resume
            )
        except sqlite3.Error:
            LOG.exception("route registry unavailable")
            return _json_error_reply(503, "route_store_unavailable", uncommitted=False)

    def _forward(
        self,
        backend: str,
        method: str,
        path: str,
        body: bytes | None,
        incoming_auth: str | None,
        *,
        explicit: bool = False,
    ) -> UpstreamReply:
        return forward_http(
            method=method,
            url=f"{self._upstream_base_url(backend)}{path}",
            body=body,
            auth_header=self._upstream_auth(backend, incoming_auth),
            timeout_secs=self.config.forward_timeout_secs,
            extra_req_headers={"X-ProofMesh-Verifier-Channel": "pmev"} if explicit else None,
        )

    def _enqueue(
        self,
        path: str,
        channel: str,
        request_id: str,
        binding: str,
        parsed: dict[str, Any],
        body: bytes,
        incoming_auth: str | None,
        *,
        resume: bool,
    ) -> UpstreamReply:
        explicit = channel == "pmev"
        policy = self.admit_draft
        eligible = (
            path == "/v1/enqueue-lean"
            and not explicit
            and policy is not None
            and _is_shared_draft(parsed)
        )

        def select_backend() -> str:
            if path == "/v1/enqueue-dag":
                return BACKEND_BETA_DAG
            if explicit or (eligible and policy is not None and policy(parsed) is True):
                return BACKEND_BETA_LEAN
            return BACKEND_PRIMARY

        route, claimed = self.store.claim(request_id, binding, select_backend)
        if not claimed:
            if route.binding is None:
                return _unavailable(route.backend, request_id)
            if route.binding != binding:
                return _json_error_reply(409, "request_conflict")
            if route.phase == "accepted":
                ack = {"request_id": request_id, "status": "replayed"}
                return UpstreamReply(200, json.dumps(ack).encode())
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")

        while True:
            try:
                reply = self._forward(
                    route.backend, "POST", path, body, incoming_auth, explicit=explicit
                )
            except UpstreamUnreachableError as exc:
                if not exc.uncommitted:
                    return _unavailable(route.backend, request_id)
            else:
                # PMEV's insert_job checks capacity inside its write
                # transaction before insertion, including on the DAG lane.
                # Accept only the exact direct ApiError::CAPACITY response.
                if not (
                    route.backend in (BACKEND_BETA_LEAN, BACKEND_BETA_DAG)
                    and reply.status == 503
                    and reply.content_type == "application/json"
                    and reply.body == b'{"error":"queue_capacity_exceeded"}'
                ):
                    break

            # Either the connection failed before sending any bytes or
            # PMEV confirmed that it did not insert this request.
            if eligible and route.backend == BACKEND_BETA_LEAN:
                route = self.store.transition(request_id, route, phase="fallback")
                continue
            if resume and route.backend == BACKEND_PRIMARY:
                self.store.transition(request_id, route, phase="retryable_sync")
                return _unavailable(route.backend, request_id)
            # Delivery reconciliation reuses a deterministic ID. Leave
            # that binding retryable only on its original primary lane.
            # Never advertise a refundable terminal failure for this ID.
            request = parsed if path == "/v1/enqueue" else parsed["request"]
            if (
                route.backend == BACKEND_PRIMARY
                and re.fullmatch(r"v4-[0-9a-f]{48}", request_id)
                and request.get("capability") != "lean4:l1-draft"
            ):
                self.store.transition(request_id, route, phase="retryable")
                return _unavailable(route.backend, request_id)
            self.store.transition(request_id, route, phase="unsent")
            return _unavailable(route.backend, request_id, unsent=True)

        if reply.status == 429:
            # The pinned PMV draft queue checks capacity before pushing the
            # job. The Host also understands this code when talking to PMV
            # directly, so never pass through a lookalike from another lane.
            try:
                error = _json_object(reply.body)
            except (ValueError, RecursionError):
                return _unavailable(route.backend, request_id)
            if error.get("error") == "draft_queue_capacity_exceeded":
                if (
                    route.backend == BACKEND_PRIMARY
                    and path == "/v1/enqueue-lean"
                    and parsed["request"].get("capability") == "lean4:l1-draft"
                    and len(error) == 1
                ):
                    self.store.transition(request_id, route, phase="unsent")
                    return _unavailable(route.backend, request_id, unsent=True)
                return _unavailable(route.backend, request_id)
        if 400 <= reply.status < 500:
            return reply
        if reply.status in (200, 201, 202):
            try:
                ack = _json_object(reply.body)
            except (ValueError, RecursionError):
                return _unavailable(route.backend, request_id)
            if ack.get("request_id") == request_id and ack.get("status") in ("enqueued", "replayed"):
                self.store.transition(request_id, route, phase="accepted")
                return reply
        return _unavailable(route.backend, request_id)

    def _handle_status(
        self, request_id: str, body: bytes, incoming_auth: str | None
    ) -> UpstreamReply:
        route, probe = self.store.begin_status(request_id, self.config.forward_timeout_secs)
        if route is None and probe is None:
            return _unavailable(BACKEND_PRIMARY, request_id)
        if route and route.phase == "retryable_sync":
            # Host approvals probe before submitting. This 404 follows a
            # durable zero-byte failure, never a missing upstream record.
            return _json_error_reply(404, "not_found")
        if route and route.phase in ("unsent", "retryable"):
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")
        # Pre-upgrade primary jobs had no registry entry. Preserve their
        # read-only lookup path. A recorded owner always takes precedence.
        backend = route.backend if route else BACKEND_PRIMARY
        try:
            reply = self._forward(backend, "POST", "/v1/status", body, incoming_auth)
        except UpstreamUnreachableError:
            reply = _unavailable(backend, request_id)
        if probe is not None:
            if reply.status == 200:
                # Only bind a historical primary job to its own ID. Full
                # envelope and receipt verification remains with the Host.
                try:
                    view = _json_object(reply.body)
                    request = view.get("request", view)
                    if (
                        not isinstance(request, dict)
                        or request.get("request_id") != request_id
                        or view.get("request_id", request_id) != request_id
                    ):
                        reply = _unavailable(backend, request_id)
                except (ValueError, RecursionError):
                    reply = _unavailable(backend, request_id)
            if not self.store.finish_status(request_id, probe, reply.status):
                return _unavailable(backend, request_id)
            if reply.status == 404:
                return reply
        if reply.status >= 500 or reply.status == 404:
            # A missing or unreachable status cannot prove non-acceptance.
            return _unavailable(backend, request_id)
        return reply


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
