#!/usr/bin/env python3
"""ProofMesh PMEV verification router.

By default all jobs stay on PRIMARY_URL. Explicit PMEV single-file and DAG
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

ROUTER_AUTO_DRAFT=1 enables the bounded rollout in pmev_rollout.py.
ROUTER_PUBLIC_L1=1 enables independently authorized, explicit trial jobs.
Both require authenticated direct pool statistics. Keep the same journal,
terminal credential and query endpoints when disabling new admissions.
"""

from __future__ import annotations

import dataclasses
import functools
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
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from pmev_pool import PoolReader
    from pmev_rollout import Rollout

LOG = logging.getLogger("pmev_gray_router")

MAX_BODY_BYTES: int = 28 * 1024 * 1024  # 28 MiB
FORWARD_TIMEOUT_SECS: float = 45.0
DEFAULT_SINGLE_FILE_SOURCE_LIMIT: int = 2 * 1024 * 1024  # 2 MiB
DEFAULT_LEAN_BODY_LIMIT: int = 2_621_440  # Host/PMV MAX_LEAN_PAYLOAD_BYTES
PMEV_SINGLE_FILE_SOURCE_LIMIT: int = 8 * 1024 * 1024
PMEV_LEAN_BODY_LIMIT: int = 12 * 1024 * 1024
PMEV_DAG_BODY_LIMIT: int = 24 * 1024 * 1024
PMEV_SIGNATURE_LIMIT: int = 16_384
FORMAL_SIGNATURE_LIMITS = (PMEV_SIGNATURE_LIMIT, 65_536)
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
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username is not None:
        raise ValueError("invalid upstream origin")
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
    auto_draft: bool = False
    public_l1: bool = False
    pool_id: str = ""
    terminal_token: str | None = None
    primary_max_drafts: int = 0
    primary_drafts_per_minute: int = 0
    primary_queue_stop: int = 0
    public_l1_wait_ms: int = 0
    formal_signature_max_bytes: int = PMEV_SIGNATURE_LIMIT

    def __post_init__(self) -> None:
        if type(self.public_l1_wait_ms) is not int or not 0 <= self.public_l1_wait_ms <= 3000:
            raise ValueError("ROUTER_PUBLIC_L1_WAIT_MS must be an integer from 0 to 3000")
        if (
            type(self.formal_signature_max_bytes) is not int
            or self.formal_signature_max_bytes not in FORMAL_SIGNATURE_LIMITS
        ):
            raise ValueError("PMEV_FORMAL_SIGNATURE_MAX_BYTES must be 16384 or 65536")

    @property
    def protect_primary(self) -> bool:
        # Switching off the canary must not inadvertently remove the limits
        # on the old fleet. Keep the three limits set during drain.
        return self.auto_draft or any((
            self.primary_max_drafts, self.primary_drafts_per_minute, self.primary_queue_stop,
        ))

    @staticmethod
    def offer_is_current(sample: dict[str, Any] | None, now: float) -> bool:
        """Recheck the offer at claim time, including any local deadlines."""
        if not isinstance(sample, dict):
            return False
        # Only PoolReader snapshots carry a freshness method. Never take
        # clock adjustments or local deadlines from fields in the report.
        is_fresh = getattr(sample, "is_fresh", None)
        if callable(is_fresh):
            return is_fresh(now) is True
        # Plain dictionaries and older readers get the strict pool window.
        start, end = sample.get("as_of_ms"), sample.get("valid_until_ms")
        return (type(start) is int and type(end) is int
                and 0 <= start < end <= 2**63 - 1 and end - start <= 30_000
                and start / 1000 <= now < end / 1000)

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
        # An explicit capability must match exactly, including whitespace.
        signature_limit = os.environ.get(
            "PMEV_FORMAL_SIGNATURE_MAX_BYTES", str(PMEV_SIGNATURE_LIMIT)
        )
        if signature_limit not in map(str, FORMAL_SIGNATURE_LIMITS):
            raise ValueError("PMEV_FORMAL_SIGNATURE_MAX_BYTES must be 16384 or 65536")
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
            auto_draft=_env_first("ROUTER_AUTO_DRAFT") == "1",
            public_l1=_env_first("ROUTER_PUBLIC_L1") == "1",
            pool_id=_env_first("ROUTER_PMEV_POOL_ID"),
            terminal_token=_env_first("ROUTER_TERMINAL_TOKEN") or None,
            primary_max_drafts=int(_env_first("ROUTER_PRIMARY_MAX_DRAFTS", default="0")),
            primary_drafts_per_minute=int(_env_first("ROUTER_PRIMARY_DRAFTS_PER_MINUTE", default="0")),
            primary_queue_stop=int(_env_first("ROUTER_PRIMARY_QUEUE_STOP", default="0")),
            public_l1_wait_ms=int(_env_first("ROUTER_PUBLIC_L1_WAIT_MS", default="0")),
            formal_signature_max_bytes=int(signature_limit),
        )


@dataclasses.dataclass(frozen=True)
class Route:
    backend: str
    binding: str | None  # Historical rows have no digest and are query-only.
    phase: str
    origin: str | None = None
    pool_id: str | None = None
    envelope: str | None = None


def _envelope_hash(request: dict[str, Any]) -> str:
    encoded = json.dumps(request, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(encoded.encode()).hexdigest()


class _AutoOfferChanged(Exception):
    """Discard this uncommitted choice and its provisional counters."""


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
            for column, kind in (
                ("origin", "TEXT"), ("pool_id", "TEXT"), ("envelope", "TEXT"),
                ("lane", "TEXT"), ("environment", "TEXT"), ("primary_at", "REAL"),
                ("terminal", "TEXT"), ("completed_at", "REAL"), ("uncertain", "INTEGER"),
            ):
                if column not in cols:
                    self._conn.execute(f"ALTER TABLE beta_routes ADD COLUMN {column} {kind}")
            for column in ("primary_at", "pool_id"):
                self._conn.execute(
                    f"CREATE INDEX IF NOT EXISTS idx_beta_routes_{column} ON beta_routes ({column})"
                )
            self._conn.execute(
                """CREATE INDEX IF NOT EXISTS idx_beta_routes_samples
                   ON beta_routes (pool_id,environment,lane,completed_at)"""
            )
            self._conn.execute(
                """CREATE INDEX IF NOT EXISTS idx_beta_routes_open ON beta_routes (backend, lane)
                   WHERE terminal IS NULL AND phase IN ('pending','accepted')"""
            )
            self._conn.execute(
                """CREATE TABLE IF NOT EXISTS rollout_health (
                   pool_id TEXT PRIMARY KEY, sample_ms INTEGER NOT NULL, healthy INTEGER NOT NULL)"""
            )
            self._conn.execute(
                """CREATE TABLE IF NOT EXISTS rollout_stage (
                   pool_id TEXT NOT NULL, environment TEXT NOT NULL, cohort TEXT NOT NULL,
                   stage INTEGER NOT NULL, offers INTEGER NOT NULL, started_at REAL NOT NULL,
                   PRIMARY KEY (pool_id, environment))"""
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
            # Only pre-send waits have deadlines. The per-pool slot and route
            # phase always change together, including after a writer restart.
            self._conn.execute(
                """CREATE TABLE IF NOT EXISTS route_waits (
                   request_id TEXT PRIMARY KEY NOT NULL, pool_id TEXT UNIQUE NOT NULL,
                   token_hash BLOB NOT NULL, started_mono REAL NOT NULL, deadline_mono REAL NOT NULL,
                   started_wall REAL NOT NULL, deadline_wall REAL NOT NULL)"""
            )
            self._expire_waits()

    def _finish_wait(self, request_id: str, pool_id: str, phase: str) -> None:
        # All callers hold BEGIN IMMEDIATE. A stale waiter must never revoke
        # or reacquire a committed send, even if its deadline has passed.
        changed = self._conn.execute(
            """UPDATE beta_routes SET phase=? WHERE request_id=? AND pool_id=?
               AND backend=? AND lane='trial' AND phase='retryable' AND terminal IS NULL
               AND EXISTS (SELECT 1 FROM route_waits w WHERE w.request_id=beta_routes.request_id
                           AND w.pool_id=beta_routes.pool_id)""",
            (phase, request_id, pool_id, BACKEND_BETA_LEAN),
        )
        if changed.rowcount != 1 or self._conn.execute(
            "DELETE FROM route_waits WHERE request_id=? AND pool_id=?", (request_id, pool_id),
        ).rowcount != 1:
            raise sqlite3.DatabaseError("lost pre-send wait")

    def _expire_waits(self) -> None:
        # Local processes share a monotonic clock. Also bound wall time so a
        # reboot or a rollback before either start cannot prolong a wait.
        expired = self._conn.execute(
            """SELECT request_id, pool_id FROM route_waits
               WHERE NOT (started_mono <= :mono AND :mono < deadline_mono
                      AND started_wall <= :wall AND :wall < deadline_wall)""",
            {"mono": time.monotonic(), "wall": time.time()},
        ).fetchall()
        for request_id, pool_id in expired:
            self._finish_wait(request_id, pool_id, "unsent")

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
        # Read both markers in one snapshot. A retryable primary retains its
        # original retry policy, and a beta row alone can never grant a wait.
        row = self._conn.execute(
            """SELECT backend, binding, phase, origin, pool_id, envelope,
                      CASE WHEN backend=? AND lane='trial' AND phase='retryable' AND terminal IS NULL
                           THEN EXISTS (SELECT 1 FROM route_waits w
                                        WHERE w.request_id=r.request_id AND w.pool_id=r.pool_id)
                           ELSE 0 END
               FROM beta_routes r WHERE request_id=?""",
            (BACKEND_BETA_LEAN, request_id),
        ).fetchone()
        if row is None:
            return None
        backend, binding, phase, origin, pool_id, envelope, waiting = row
        if backend == "beta":
            backend = BACKEND_BETA_LEAN
        if backend not in (BACKEND_PRIMARY, BACKEND_BETA_LEAN, BACKEND_BETA_DAG):
            raise sqlite3.DatabaseError("unrecognized route backend")
        if phase not in (
            "probing", "probe_failed", "pending", "accepted",
            "unsent", "retryable", "retryable_sync",
        ):
            raise sqlite3.DatabaseError("unrecognized route phase")
        return Route(backend, binding, "waiting" if waiting else phase, origin, pool_id, envelope)

    def _current(self, request_id: str) -> Route | None:
        route = self._read(request_id)
        if route and route.phase == "waiting":
            if not self._conn.in_transaction:
                self._conn.execute("BEGIN IMMEDIATE")
            self._expire_waits()
            # Another process may have promoted this wait before we acquired
            # the write lock. Never report an uncommitted send from a stale read.
            route = self._read(request_id)
            if route is None:
                raise sqlite3.DatabaseError("missing wait route")
        return route

    def get(self, request_id: str) -> Route | None:
        with self._lock, self._conn:
            return self._current(request_id)

    def lookup(self, request_id: str) -> str | None:
        route = self.get(request_id)
        return route.backend if route else None

    def begin_status(self, request_id: str, timeout_secs: float) -> tuple[Route | None, float | None]:
        """Serialize first lookups without holding a DB lock over the network."""
        deadline = time.monotonic() + timeout_secs
        while True:
            with self._lock, self._conn:
                prior = self._current(request_id)
                if prior and prior.phase not in ("probing", "probe_failed"):
                    return prior, None

                self._conn.execute("BEGIN IMMEDIATE")
                now = time.time()
                # Only a read-only probe can be deleted after a process crash.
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
        self, request_id: str, binding: str, request: dict[str, Any],
        select_backend: Callable[[sqlite3.Connection, float], tuple[Route, str | None]],
        *, wait_token: bytes | None = None, wait_deadline: float | None = None,
        auto_current: Callable[[], bool] | None = None,
    ) -> tuple[Route, bool]:
        """Claim one send or one pre-send wait. Only pending authorizes I/O."""
        envelope = _envelope_hash(request)
        environment = request.get("environment_id")
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            prior = self._current(request_id)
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
                    return dataclasses.replace(prior, phase="pending"), True
                return prior, False
            now = time.time()
            route, lane = select_backend(self._conn, now)
            if route.phase == "waiting":
                if not (
                    lane == "trial" and route.backend == BACKEND_BETA_LEAN
                    and route.binding == binding and binding and route.origin and route.pool_id
                    and isinstance(environment, str) and environment.strip()
                    and isinstance(wait_token, bytes) and len(wait_token) == 16
                    and wait_deadline is not None
                ):
                    raise sqlite3.DatabaseError("invalid pre-send wait")
                self._expire_waits()
                wall, mono = time.time(), time.monotonic()
                # A competing request has its own durable unsent assignment.
                # Its ID cannot acquire a later slot or be rerouted on retry.
                held = wall >= now and mono < wait_deadline <= mono + 3 and self._conn.execute(
                    """INSERT INTO route_waits
                       (request_id,pool_id,token_hash,started_mono,deadline_mono,started_wall,deadline_wall)
                       VALUES (?,?,?,?,?,?,?) ON CONFLICT(pool_id) DO NOTHING""",
                    (request_id, route.pool_id, hashlib.sha256(wait_token).digest(), mono, wait_deadline,
                     wall, wall + (wait_deadline - mono)),
                ).rowcount == 1
                route = dataclasses.replace(route, phase="waiting" if held else "unsent", envelope=envelope)
            elif route.phase not in ("pending", "unsent"):
                raise sqlite3.DatabaseError("invalid initial route phase")
            # Older routers answer retryable locally with uncommitted=false
            # and can retry only PRIMARY. Store this marker for beta trials
            # with the slot in the same transaction, so even old status
            # readers cannot probe an upstream while the request is waiting.
            stored_phase = "retryable" if route.phase == "waiting" else route.phase
            primary_at = now if route.backend == BACKEND_PRIMARY and route.phase == "pending" and lane else None
            self._conn.execute(
                """INSERT INTO beta_routes
                   (request_id, backend, created_at, binding, phase, origin, pool_id,
                    envelope, lane, environment, primary_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (request_id, route.backend, now, binding, stored_phase, route.origin,
                 route.pool_id, envelope, lane,
                 environment if isinstance(environment, str) else None, primary_at),
            )
            # Include time spent in stage/limit queries and the INSERT. The
            # connection context rolls back the entire choice before retry.
            if lane == "auto" and (auto_current is None or not auto_current()):
                raise _AutoOfferChanged
            return route, route.phase in ("waiting", "pending")

    def resolve_wait(
        self, request_id: str, owner: Route, *, wait_token: bytes,
        ready: Callable[[float], bool] | None = None,
    ) -> tuple[Route, bool]:
        """Recheck cached admission under the write lock, or abandon if ready is omitted."""
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            route = self._current(request_id)
            if route is None:
                raise sqlite3.DatabaseError("missing wait route")
            if route.phase != "waiting" or route != owner or not route.pool_id:
                return route, False
            # A journal reader cannot recover the original holder's capability.
            if not isinstance(wait_token, bytes) or len(wait_token) != 16 or not self._conn.execute(
                "SELECT 1 FROM route_waits WHERE request_id=? AND pool_id=? AND token_hash=?",
                (request_id, route.pool_id, hashlib.sha256(wait_token).digest()),
            ).fetchone():
                return route, False
            if ready is not None:
                # The callback may only read an in-memory snapshot. Recheck
                # both deadlines after it returns, before granting a send.
                admitted = ready(time.time()) is True
                current = self._current(request_id)
                if current is None:
                    raise sqlite3.DatabaseError("missing wait route")
                if current != owner or not admitted:
                    return current, False
            phase = "pending" if ready is not None else "unsent"
            self._finish_wait(request_id, route.pool_id, phase)
            return dataclasses.replace(route, phase=phase), phase == "pending"

    def transition(
        self, request_id: str, owner: Route, *, phase: str,
        primary: str | None = None, rollout: Rollout | None = None,
    ) -> Route:
        """Only the original sender may finalize or transfer its pending claim."""
        if owner.phase != "pending":
            raise sqlite3.DatabaseError("not a send claim")
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            if phase == "fallback" and owner.backend == BACKEND_BETA_LEAN and primary:
                now = time.time()
                if rollout and not rollout.primary_room(self._conn, now):
                    updated = dataclasses.replace(owner, phase="unsent")
                else:
                    updated = Route(BACKEND_PRIMARY, owner.binding, "pending", primary)
                    self._conn.execute(
                        "UPDATE beta_routes SET primary_at=?, lane='draft' WHERE request_id=?",
                        (now, request_id),
                    )
            elif phase in ("accepted", "unsent", "retryable", "retryable_sync"):
                updated = dataclasses.replace(owner, phase=phase)
            else:
                raise ValueError("invalid route transition")
            result = self._conn.execute(
                """UPDATE beta_routes SET backend=?, phase=?, origin=?, pool_id=?
                   WHERE request_id=? AND binding=? AND backend=? AND phase='pending'
                   AND (terminal IS NULL OR ?='accepted')""",
                (updated.backend, updated.phase, updated.origin, updated.pool_id,
                 request_id, owner.binding, owner.backend, phase),
            )
            if result.rowcount != 1:
                raise sqlite3.DatabaseError("lost send claim")
        return updated

    def _reset_pool(self, pool_id: str) -> None:
        self._conn.execute("DELETE FROM rollout_stage WHERE pool_id=?", (pool_id,))
        self._conn.execute(
            """INSERT INTO rollout_health VALUES (?,?,0)
               ON CONFLICT(pool_id) DO UPDATE SET healthy=0,
                   sample_ms=MAX(sample_ms,excluded.sample_ms)""",
            (pool_id, int(time.time() * 1000)),
        )

    def pause_pool(self, pool_id: str, *, stale_only: bool = False) -> None:
        """Persist monitor outages even if no request arrived during the gap."""
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            if stale_only:
                row = self._conn.execute(
                    "SELECT sample_ms FROM rollout_health WHERE pool_id=?", (pool_id,),
                ).fetchone()
                if not row or row[0] >= int((time.time() - 30) * 1000):
                    return
            self._reset_pool(pool_id)

    def _pause(self, request_id: str) -> None:
        row = self._conn.execute(
            """SELECT pool_id FROM beta_routes WHERE request_id=? AND lane='auto'
               AND terminal IS NULL AND phase IN ('pending','accepted')""", (request_id,),
        ).fetchone()
        if row:
            self._reset_pool(row[0])
            self._conn.execute("UPDATE beta_routes SET uncertain=1 WHERE request_id=?", (request_id,))

    def uncertain(self, request_id: str) -> None:
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            self._pause(request_id)

    def record_terminal(self, request_id: str, envelope: str, terminal: str) -> int:
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            row = self._conn.execute(
                "SELECT phase, envelope, terminal, lane FROM beta_routes WHERE request_id=?",
                (request_id,),
            ).fetchone()
            if row is None:
                return 404
            # Trial jobs use the Host's verified decision journal, not the
            # draft completion channel. They never occupy a draft allowance.
            if row[0] not in ("pending", "accepted") or row[1] != envelope or row[3] == "trial":
                return 409
            if row[2] is not None:
                return 200 if row[2] == terminal else 409
            if terminal not in ("passed", "failed"):
                self._pause(request_id)
            self._conn.execute(
                """UPDATE beta_routes SET completed_at=?, terminal=? WHERE request_id=?""",
                (time.time(), terminal, request_id),
            )
            return 200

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


def _remaining_send_time(deadline: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        # The trial's send claim committed. A timeout must never release it.
        raise UpstreamUnreachableError("admission deadline", uncommitted=False)
    return remaining


def forward_http(
    method: str,
    url: str,
    body: bytes | None,
    auth_header: str | None,
    timeout_secs: float,
    extra_req_headers: dict[str, str] | None = None,
    max_response: int | None = None,
    bounded_exchange: bool = False,
    send_deadline: float | None = None,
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
    if send_deadline is not None:
        timeout_secs = min(timeout_secs, _remaining_send_time(send_deadline))
    conn = conn_cls(parsed.hostname, parsed.port, timeout=timeout_secs)
    deadline = send_deadline if send_deadline is not None else time.monotonic() + timeout_secs
    try:
        if send_deadline is not None:
            conn.timeout = min(timeout_secs, _remaining_send_time(send_deadline))
        conn.connect()
        if send_deadline is not None:
            _remaining_send_time(send_deadline)
    except UpstreamUnreachableError:
        conn.close()
        raise
    except (TimeoutError, socket.timeout, http.client.HTTPException, OSError) as exc:
        conn.close()
        # Only a pre-send failure within the original budget may release a trial.
        within_budget = send_deadline is None or time.monotonic() < send_deadline
        raise UpstreamUnreachableError(str(exc), uncommitted=within_budget) from exc

    target_path = parsed.path or "/"
    if parsed.query:
        target_path = f"{target_path}?{parsed.query}"
    timer = None
    if bounded_exchange and conn.sock is not None:
        # http.client timeouts are per socket operation. A slow stream of
        # bytes must not monopolize the small status-poll allowance.
        transport = conn.sock

        def interrupt_read() -> None:
            try:
                transport.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

        timer = threading.Timer(max(0.0, deadline - time.monotonic()), interrupt_read)
        timer.daemon = True
        timer.start()
    try:
        if send_deadline is not None:
            _remaining_send_time(send_deadline)
        conn.request(method, target_path, body=body, headers=headers)
        resp = conn.getresponse()
        resp_body = resp.read() if max_response is None else resp.read(max_response + 1)
        if bounded_exchange and time.monotonic() >= deadline:
            raise UpstreamUnreachableError("exchange deadline", uncommitted=False)
        if max_response is not None and len(resp_body) > max_response:
            raise UpstreamUnreachableError("oversized response", uncommitted=False)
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
        if timer:
            timer.cancel()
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


def _sealed_refusal(reply: UpstreamReply, request_id: str, pool_id: str, body: bytes) -> bool:
    if reply.status != 503 or reply.content_type != "application/json":
        return False
    try:
        answer = _json_object(reply.body)
    except (ValueError, RecursionError):
        return False
    return answer.get("sealed") is True and answer == {
        "error": "queue_capacity_exceeded", "request_id": request_id,
        "pool_id": pool_id, "body_sha256": hashlib.sha256(body).hexdigest(), "sealed": True,
    }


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


def _is_small_l1(payload: dict[str, Any]) -> bool:
    source = payload.get("source")
    member = payload.get("submitter_member_id")
    return (
        payload["request"].get("bench_id") not in ("lean4-glue", "lean4-auto-close")
        and payload.get("target_module") is None
        and payload.get("required_modules", []) == []
        and isinstance(source, str) and 0 < len(source.encode()) < 256 * 1024
        and isinstance(member, str) and bool(re.fullmatch(r"[!-~]{1,64}", member))
    )


def _valid_trial_signatures(signatures: Any, single_limit: int) -> bool:
    """Only a single signature in a module-free L1 trial can use the larger limit."""
    if not isinstance(signatures, list) or not 1 <= len(signatures) <= 128:
        return False
    limit = single_limit if len(signatures) == 1 else PMEV_SIGNATURE_LIMIT
    return all(
        isinstance(s, str) and s.strip() and "\0" not in s and len(s.encode("utf-8")) <= limit
        for s in signatures
    )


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
        pools: PoolReader | None = None,
        rollout: Rollout | None = None,
    ) -> None:
        self.config = config
        self.store = store
        self.pools = pools
        self.rollout = rollout
        self._admission_polls = threading.BoundedSemaphore(4)
        if config.terminal_token and (
            config.terminal_token in (
                config.inbound_submit_token, config.primary_submit_token,
                config.beta_submit_token, config.beta_dag_submit_token,
            ) or (pools and pools.has_token(config.terminal_token))
        ):
            raise ValueError("terminal notifications require a separate credential")
        if (pools or config.terminal_token) and not config.inbound_submit_token:
            raise ValueError("pool statistics and terminal reporting require inbound authentication")
        if config.auto_draft or config.public_l1:
            if not (config.pool_id and pools and pools.has_origin(config.pool_id, config.beta_url)
                    and config.inbound_submit_token and config.beta_submit_token):
                raise ValueError("admission requires authenticated, pinned pool and beta origin")
            if config.db_path == ":memory:":
                raise ValueError("admission requires durable route storage")
        if config.protect_primary:
            if not (config.primary_submit_token and config.terminal_token and rollout
                    and min(config.primary_max_drafts, config.primary_drafts_per_minute,
                            config.primary_queue_stop) > 0):
                raise ValueError("automatic draft routing requires primary limits and terminal reporting")
        if bool(rollout) != config.protect_primary or (rollout and admit_draft):
            raise ValueError("inconsistent draft admission configuration")
        # Compatibility hook for the legacy transport tests only.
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

    def _terminal(self, incoming_auth: str | None, body: bytes) -> UpstreamReply:
        token = self.config.terminal_token
        if not token:
            return _json_error_reply(404, "not_found")
        if not hmac.compare_digest((incoming_auth or "").encode(), f"Bearer {token}".encode()):
            return _json_error_reply(401, "unauthorized")
        try:
            item = _json_object(body)
            request = item.get("request")
            if not (
                item.keys() == {"request_id", "request", "status", "late", "refunded"}
                and isinstance(request, dict)
                and isinstance(item["request_id"], str)
                and item["request_id"] == request.get("request_id")
                and item["status"] in ("passed", "failed", "error")
                and type(item["late"]) is bool and type(item["refunded"]) is bool
            ):
                raise ValueError("invalid terminal notification")
            terminal = ("late-" if item["late"] else "") + item["status"]
            if item["refunded"]:
                terminal += "-refunded"
            status = self.store.record_terminal(item["request_id"], _envelope_hash(request), terminal)
        except (ValueError, RecursionError):
            return _json_error_reply(400, "invalid_terminal")
        except sqlite3.Error:
            return _json_error_reply(503, "route_store_unavailable")
        if status != 200:
            return _json_error_reply(status, "unknown_or_conflicting_terminal")
        return UpstreamReply(200, json.dumps({"ok": True, "request_id": item["request_id"]}).encode())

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

        if clean_path == "/v1/record_terminal" and method == "POST":
            return self._terminal(incoming_auth, body)

        auth_err = self._check_inbound_auth(incoming_auth)
        if auth_err is not None:
            return auth_err

        pool_path = re.fullmatch(r"/pools/([^/]+)/v1/stats", clean_path)
        if pool_path and method == "GET" and self.pools:
            stats = self.pools.stats(pool_path[1])
            if stats is None:
                return _json_error_reply(503, "pool_unavailable")
            return UpstreamReply(200, json.dumps(stats, separators=(",", ":")).encode())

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
        send_deadline: float | None = None,
        origin: str | None = None,
        owner_pool: str | None = None,
        admission_pool: str | None = None,
        status_timeout: float | None = None,
    ) -> UpstreamReply:
        # The stored origin pins the route, but cannot authorize sending a
        # fresh credential to an address removed from configuration.
        auth = self._upstream_auth(backend, incoming_auth)
        if origin and backend == BACKEND_BETA_LEAN and owner_pool and self.pools:
            auth = self.pools.auth_header(owner_pool, origin)
            if auth is None:
                raise UpstreamUnreachableError("retired route origin", uncommitted=True)
        elif origin and (
            origin != self._upstream_base_url(backend)
            or (backend == BACKEND_BETA_LEAN and owner_pool and self.config.pool_id
                and owner_pool != self.config.pool_id)
        ):
            raise UpstreamUnreachableError("retired route origin", uncommitted=True)
        timeout = self.config.forward_timeout_secs if status_timeout is None else status_timeout
        if send_deadline is not None:
            timeout = min(timeout, _remaining_send_time(send_deadline))
        extra = {"X-ProofMesh-Verifier-Channel": "pmev"} if explicit else {}
        if admission_pool:
            path = "/v1/admit-lean"
            extra["X-ProofMesh-Pool-Id"] = admission_pool
            if explicit:
                extra["X-ProofMesh-Public-L1"] = "1"
        return forward_http(
            method=method,
            url=f"{origin or self._upstream_base_url(backend)}{path}",
            body=body,
            auth_header=auth,
            timeout_secs=timeout,
            extra_req_headers=extra or None,
            bounded_exchange=status_timeout is not None or admission_pool is not None,
            max_response=262_144 if status_timeout is not None or admission_pool else None,
            **({"send_deadline": send_deadline} if send_deadline is not None else {}),
        )

    def _wait_for_public_l1(
        self, request_id: str, owner: Route, token: bytes, deadline: float,
        ready: Callable[[float], bool],
    ) -> tuple[Route, bool]:
        # Poll only the background reader's cache, outside the journal lock.
        # A promising sample must still survive a fresh check under the writer lock.
        first = True
        while (remaining := deadline - time.monotonic()) > 0:
            # Leave room for one check even if the entire budget (or what
            # remains after acquiring the journal) fits in a single tick.
            time.sleep(min(0.1, remaining / 2 if first else remaining))
            first = False
            if time.monotonic() >= deadline:
                break
            if ready(time.time()):
                current, claimed = self.store.resolve_wait(
                    request_id, owner, wait_token=token, ready=ready,
                )
                if current.phase != "waiting":
                    # The short cutoff governs promotion under the writer lock.
                    # Once committed, only the overall send deadline applies.
                    return current, claimed
        return self.store.resolve_wait(request_id, owner, wait_token=token)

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
        request = parsed if path == "/v1/enqueue" else parsed["request"]
        draft = not explicit and request.get("capability") == "lean4:l1-draft"
        trial = request_id.startswith("pmformal-")
        started = time.monotonic() if trial and self.config.public_l1_wait_ms else None
        eligible = (
            path == "/v1/enqueue-lean"
            and draft
            and (policy is not None or (self.config.auto_draft and _is_small_l1(parsed)))
            and _is_shared_draft(parsed)
        )
        pool = self.config.pool_id
        sample: dict[str, Any] | None = None
        # Gate new claims and wait slots only. Existing bindings keep their journal outcome.
        trial_shape = (
            trial and path == "/v1/enqueue-lean" and _is_small_l1(parsed)
            and _valid_trial_signatures(
                parsed.get("signatures"), self.config.formal_signature_max_bytes
            )
        )

        def trial_eligible(offer: dict[str, Any] | None, now: float) -> bool:
            env = request.get("environment_id")
            return bool(
                self.config.public_l1 and explicit and trial_shape
                and re.fullmatch(r"pmformal-[0-9a-f]{64}", request_id)
                and request.get("capability") == "lean4:l1"
                and parsed.get("allow_sorry", False) is False
                and (started is None or (isinstance(env, str) and env.strip()))
                and offer and offer.get("l1_environment") == env and offer.get("pool_id") == pool
                and self.config.offer_is_current(offer, now)
                and offer["review_ready"] and offer["shared_free"] > 0
            )

        wait_token = wait_deadline = send_deadline = None
        if started is not None:
            send_deadline = started + self.config.forward_timeout_secs
            if self.config.public_l1 and explicit and trial_shape:
                wait_token = os.urandom(16)
                wait_deadline = min(started + self.config.public_l1_wait_ms / 1000, send_deadline)

        last_read = 0.0

        def read_offer() -> tuple[dict[str, Any] | None, float]:
            nonlocal sample, last_read
            sample = self.pools.snapshot(pool) if self.pools else None
            checked_at = time.time()
            if checked_at < last_read:
                sample = None
            last_read = max(last_read, checked_at)
            return sample, last_read

        def auto_current() -> bool:
            # Cache only. An identical refresh is usable if the new generation
            # itself still satisfies all local deadlines.
            assert self.rollout is not None
            current = self.pools.snapshot(pool) if self.pools else None
            checked_at = time.time()
            return (checked_at >= last_read and current == sample
                    and self.rollout.offer_is_current(current, checked_at))

        def select_backend(db: sqlite3.Connection, now: float) -> tuple[Route, str | None]:
            nonlocal eligible, sample
            # Read the in-memory cache only after acquiring the claim. A
            # refresh or outage may have replaced it while waiting for SQLite.
            if trial_shape or (eligible and policy is not None):
                sample, checked_at = read_offer()
                if checked_at < now:
                    sample = None
                now = max(now, checked_at)
                if sample and sample.get("l1_environment") != request.get("environment_id"):
                    eligible, sample = False, None
            backend, lane, owner_pool, phase = BACKEND_PRIMARY, None, None, "pending"
            if trial:
                backend, owner_pool, lane = BACKEND_BETA_LEAN, pool, "trial"
                valid = trial_eligible(sample, now) and (
                    send_deadline is None or time.monotonic() < send_deadline < float("inf")
                )
                if (valid and wait_token is not None
                        and sample["formal_compute"]["free"] == sample["formal_compute"]["members"] == 0):
                    phase = "waiting"
                elif not (
                    valid
                    and sample["formal_compute"]["free"] > 0
                    and sample["formal_compute"]["members"] > 0
                ):
                    phase = "unsent"
            elif path == "/v1/enqueue-dag":
                backend = BACKEND_BETA_DAG
            elif explicit or (eligible and policy is not None and policy(parsed) is True):
                backend = BACKEND_BETA_LEAN
            elif draft and self.config.terminal_token:
                # Auto-close probes are synchronous and have no PG job or
                # settlement outbox. Charge the minute limit only.
                lane = "probe" if request.get("bench_id") == "lean4-auto-close" else "draft"
                if self.rollout:
                    if eligible:
                        choice = self.rollout.choose(db, now, request["environment_id"], read_offer)
                        if choice is not None:
                            lane, owner_pool = choice, pool
                    if lane == "auto" and retries >= 2:
                        # Continuous changes consume one opportunity, never
                        # spin, and still respect primary capacity.
                        lane = "baseline"
                    if lane == "auto":
                        backend = BACKEND_BETA_LEAN
                    elif not self.rollout.primary_room(db, now):
                        phase = "unsent"
            origin = self._upstream_base_url(backend)
            return Route(backend, binding, phase, origin, owner_pool), lane

        retries = 0
        while True:
            try:
                route, claimed = self.store.claim(
                    request_id, binding, request, select_backend,
                    wait_token=wait_token, wait_deadline=wait_deadline, auto_current=auto_current,
                )
                break
            except _AutoOfferChanged:
                retries += 1
        if claimed and route.phase == "waiting":
            assert wait_token is not None and wait_deadline is not None and sample
            owner = route
            first_ms = sample["as_of_ms"]

            def ready(now: float) -> bool:
                if not (self.config.public_l1_wait_ms and self.pools
                        and owner.pool_id == pool == self.config.pool_id
                        and owner.origin == self.config.beta_url and self.pools.has_origin(pool, owner.origin)):
                    return False
                current = self.pools.snapshot(pool)
                checked_at = time.time()
                return bool(
                    current and checked_at >= now
                    and trial_eligible(current, checked_at)
                    and current["as_of_ms"] > first_ms
                    and current["formal_compute"]["free"] > 0
                    and current["formal_compute"]["members"] > 0
                )

            route, claimed = self._wait_for_public_l1(request_id, owner, wait_token, wait_deadline, ready)
        if not claimed or route.phase != "pending":
            if route.binding is None:
                return _unavailable(route.backend, request_id)
            if route.binding != binding:
                return _json_error_reply(409, "request_conflict")
            if route.phase == "accepted":
                ack = {"request_id": request_id, "status": "replayed"}
                return UpstreamReply(200, json.dumps(ack).encode())
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")

        # Bind the original budget once. Other lanes keep their existing call contract.
        send = (self._forward if send_deadline is None
                else functools.partial(self._forward, send_deadline=send_deadline))
        while True:
            admission = route.pool_id if route.backend == BACKEND_BETA_LEAN else None
            try:
                reply = send(
                    route.backend, "POST", path, body, incoming_auth, explicit=explicit,
                    origin=route.origin, admission_pool=admission,
                )
            except UpstreamUnreachableError as exc:
                if admission and not trial:
                    self.store.uncertain(request_id)
                if not exc.uncommitted:
                    return _unavailable(route.backend, request_id)
            else:
                # PMEV's insert_job checks capacity inside its write
                # transaction before insertion, including on the DAG lane.
                # Accept only the exact direct ApiError::CAPACITY response.
                if admission:
                    if not _sealed_refusal(reply, request_id, admission, body):
                        if reply.status not in (200, 201, 202):
                            self.store.uncertain(request_id)
                            return _unavailable(route.backend, request_id)
                        break
                elif not (
                    route.backend in (BACKEND_BETA_LEAN, BACKEND_BETA_DAG)
                    and reply.status == 503
                    and reply.content_type == "application/json"
                    and reply.body == b'{"error":"queue_capacity_exceeded"}'
                ):
                    break

            # Either the connection failed before sending any bytes or
            # PMEV confirmed that it did not insert this request.
            if eligible and route.backend == BACKEND_BETA_LEAN:
                route = self.store.transition(request_id, route, phase="fallback",
                                              primary=self.config.primary_url, rollout=self.rollout)
                if route.phase == "unsent":
                    return _unavailable(route.backend, request_id, unsent=True)
                continue
            if resume and route.backend == BACKEND_PRIMARY:
                self.store.transition(request_id, route, phase="retryable_sync")
                return _unavailable(route.backend, request_id)
            # Delivery reconciliation reuses a deterministic ID. Leave
            # that binding retryable only on its original primary lane.
            # Never advertise a refundable terminal failure for this ID.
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
            # The Host cancels these direct PMV input rejections before it
            # creates a terminal outbox item. They cannot occupy a draft
            # execution slot, but still count against the minute budget.
            if draft and route.backend == BACKEND_PRIMARY and reply.status in (400, 413, 422):
                self.store.transition(request_id, route, phase="unsent")
            return reply
        if reply.status in (200, 201, 202):
            try:
                ack = _json_object(reply.body)
            except (ValueError, RecursionError):
                ack = {}
            if ack.get("request_id") == request_id and ack.get("status") in ("enqueued", "replayed"):
                self.store.transition(request_id, route, phase="accepted")
                return reply
        if admission:
            self.store.uncertain(request_id)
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
        if route and route.phase in ("waiting", "unsent", "retryable"):
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")
        # Pre-upgrade primary jobs had no registry entry. Preserve their
        # read-only lookup path. A recorded owner always takes precedence.
        backend = route.backend if route else BACKEND_PRIMARY
        limited = bool(route and route.pool_id and backend == BACKEND_BETA_LEAN)
        if limited and not self._admission_polls.acquire(blocking=False):
            return _unavailable(backend, request_id)
        try:
            reply = self._forward(backend, "POST", "/v1/status", body, incoming_auth,
                                  origin=route.origin if route else None,
                                  owner_pool=route.pool_id if route else None,
                                  status_timeout=min(2, self.config.forward_timeout_secs) if limited else None)
        except UpstreamUnreachableError:
            reply = _unavailable(backend, request_id)
        finally:
            if limited:
                self._admission_polls.release()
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
        if limited and route:
            try:
                view = _json_object(reply.body) if reply.status == 200 else {}
                if not (
                    isinstance(view.get("request"), dict)
                    and _envelope_hash(view["request"]) == route.envelope
                    and view.get("state") in ("queued", "leased", "completed", "exhausted")
                ):
                    raise ValueError("unconfirmed admission status")
            except (ValueError, RecursionError):
                self.store.uncertain(request_id)
                return _unavailable(backend, request_id)
        if reply.status >= 500 or reply.status == 404:
            # A missing or unreachable status cannot prove non-acceptance.
            return _unavailable(backend, request_id)
        return reply


class PmevGrayHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True
    request_queue_size = 128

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
    pools = pressure = rollout = None
    def pause() -> None:
        store.pause_pool(config.pool_id)

    on_failure = pause if config.auto_draft else None
    if config.auto_draft:
        store.pause_pool(config.pool_id, stale_only=True)
    if _env_first("ROUTER_PMEV_POOLS"):
        from pmev_pool import PoolReader
        pools = PoolReader.from_env(on_failure=on_failure)
    if config.protect_primary:
        from pmev_rollout import PrimaryPressure, Rollout

        def read_queue() -> int:
            try:
                reply = forward_http(
                    "GET", config.primary_url + "/v1/stats", None,
                    f"Bearer {config.primary_submit_token}", 0.75, max_response=1_048_576,
                    bounded_exchange=True,
                )
            except UpstreamUnreachableError as exc:
                raise OSError("primary unavailable") from exc
            if reply.status != 200:
                raise ValueError("primary stats unavailable")
            return _json_object(reply.body).get("queued_jobs")

        pressure = PrimaryPressure(read_queue, config.primary_queue_stop, on_failure=on_failure)
        rollout = Rollout(config, pressure)
    app = PmevGrayRouterApp(config, store, pools=pools, rollout=rollout)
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
        if pressure:
            pressure.close()
        if pools:
            pools.close()
        store.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
