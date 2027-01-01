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
See PMEV_ROUTE_RECOVERY.md for the stopped-copy import and credential checks.
Pin the direct upstreams to the reviewed PMV and PMEV enqueue protocols.
Proxies must never synthesize verifier queue-capacity errors.

ROUTER_AUTO_DRAFT=1 enables the bounded rollout in pmev_rollout.py.
ROUTER_PUBLIC_L1=1 enables independently authorized, explicit trial jobs.
Both require authenticated direct pool statistics. Keep the same journal,
terminal credential and query endpoints when disabling new admissions.
"""

from __future__ import annotations

import dataclasses
import hashlib
import hmac
import http.client
import ipaddress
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
import uuid
from collections.abc import Callable
from contextlib import ExitStack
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
PMEV_SIGNATURE_LIMIT: int = 16_384  # Edge #118, per declaration in UTF-8 bytes
FORMAL_SIGNATURE_LIMITS = (PMEV_SIGNATURE_LIMIT, 65_536)
PMEV_ADMISSION_BODY_LIMIT: int = 2_621_440  # Edge #118 /v1/admit-lean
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
    # Validate before parsing. urlsplit silently removes some control characters.
    match = isinstance(raw, str) and re.fullmatch(
        r"(https?)://(\[[0-9a-f:.]+\]|[a-z0-9.-]+)(?::([0-9]{1,5}))?/?",
        raw,
        re.ASCII | re.IGNORECASE,
    )
    if not match:
        raise ValueError("invalid upstream origin")
    scheme, host, port = match.groups()
    scheme, host = scheme.lower(), host.lower()
    try:
        if host.startswith("["):
            host = f"[{ipaddress.IPv6Address(host[1:-1])}]"
        elif all(re.fullmatch(r"0x[0-9a-f]+|[0-9]+", part) for part in host.split(".")):
            # Disallow platform-dependent numeric forms such as shortened IPv4.
            host = str(ipaddress.IPv4Address(host))
        elif len(host) > 253 or not all(
            re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", part)
            for part in host.split(".")
        ):
            raise ValueError
    except ValueError:
        raise ValueError("invalid upstream host") from None
    default = 443 if scheme == "https" else 80
    number = int(port) if port else default
    if not 1 <= number <= 65535:
        raise ValueError("invalid upstream port")
    return f"{scheme}://{host}" + (f":{number}" if number != default else "")


def _valid_pool_id(value: object) -> bool:
    return (
        isinstance(value, str) and value not in (".", "..")
        and re.fullmatch(r"[a-zA-Z0-9_.:-]{1,128}", value) is not None
    )


def _center_id(value: str) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", value):
        raise ValueError("invalid upstream center ID")
    return value


@dataclasses.dataclass(frozen=True)
class Target:
    backend: str
    origin: str
    center_id: str = "by-origin"

    def __post_init__(self) -> None:
        if self.backend not in (BACKEND_PRIMARY, BACKEND_BETA_LEAN, BACKEND_BETA_DAG):
            raise ValueError("invalid upstream backend")
        object.__setattr__(self, "origin", _normalize_origin(self.origin))
        _center_id(self.center_id)


def _parse_status_targets(raw: str) -> tuple[tuple[Target, str], ...]:
    def entry(pairs: list[tuple[str, Any]]) -> tuple[Target, str]:
        fields = dict(pairs)
        if len(pairs) != 4 or fields.keys() != {"backend", "origin", "center_id", "token"}:
            raise ValueError
        token = fields.pop("token")
        return Target(**fields), token

    try:
        entries = json.loads(raw, object_pairs_hook=entry)
        if not isinstance(entries, list) or any(not isinstance(e, tuple) for e in entries):
            raise ValueError
        return tuple(entries)
    except (ValueError, RecursionError):
        raise ValueError("invalid ROUTER_STATUS_TARGETS") from None


def _parse_bind(bind_raw: str) -> tuple[str, int]:
    try:
        host, port_str = bind_raw.rsplit(":", 1)
        port = int(port_str.strip())
    except ValueError:
        raise ValueError("invalid bind address, expected HOST:PORT") from None
    host = host.strip()
    if host.startswith("[") and host.endswith("]"):
        host = host[1:-1]
    if not (0 <= port <= 65535):
        raise ValueError("invalid bind port")
    return host, port


@dataclasses.dataclass(frozen=True)
class RouterConfig:
    bind_host: str = "127.0.0.1"
    bind_port: int = 18791
    db_path: str = "/var/lib/pmev-draft-router/routes.sqlite3"
    primary_url: str = "http://127.0.0.1:8791"
    beta_url: str = "http://10.99.0.2:28791"
    beta_dag_url: str = "http://10.99.0.2:28793"
    inbound_submit_token: str | None = dataclasses.field(default=None, repr=False)
    primary_submit_token: str | None = dataclasses.field(default=None, repr=False)
    beta_submit_token: str | None = dataclasses.field(default=None, repr=False)
    beta_dag_submit_token: str | None = dataclasses.field(default=None, repr=False)
    max_body_bytes: int = MAX_BODY_BYTES
    forward_timeout_secs: float = FORWARD_TIMEOUT_SECS
    retention_secs: float = DEFAULT_RETENTION_SECS
    primary_center_id: str = "by-origin"
    beta_center_id: str = "by-origin"
    beta_dag_center_id: str = "by-origin"
    status_targets: tuple[tuple[Target, str], ...] = dataclasses.field(default=(), repr=False)
    auto_draft: bool = False
    public_l1: bool = False
    pool_id: str = ""
    terminal_token: str | None = dataclasses.field(default=None, repr=False)
    primary_max_drafts: int = 0
    primary_drafts_per_minute: int = 0
    primary_queue_stop: int = 0
    public_l1_wait_ms: int = 0
    formal_signature_max_bytes: int = PMEV_SIGNATURE_LIMIT
    _targets: tuple[Target, ...] = dataclasses.field(init=False, repr=False)

    def __post_init__(self) -> None:
        active = (
            Target(BACKEND_PRIMARY, self.primary_url, self.primary_center_id),
            Target(BACKEND_BETA_LEAN, self.beta_url, self.beta_center_id),
            Target(BACKEND_BETA_DAG, self.beta_dag_url, self.beta_dag_center_id),
        )
        object.__setattr__(self, "_targets", active)
        for key, target in zip(("primary_url", "beta_url", "beta_dag_url"), active):
            object.__setattr__(self, key, target.origin)

        def valid_token(token: str) -> bool:
            return isinstance(token, str) and re.fullmatch(r"[!-~]+", token) is not None

        for token in (
            self.inbound_submit_token, self.primary_submit_token,
            self.beta_submit_token, self.beta_dag_submit_token,
        ):
            if token is not None and not valid_token(token):
                raise ValueError("invalid submit token")

        if self.terminal_token is not None and not valid_token(self.terminal_token):
            raise ValueError("invalid terminal token")
        if self.pool_id != "" and not _valid_pool_id(self.pool_id):
            raise ValueError("invalid PMEV pool ID")
        if type(self.public_l1_wait_ms) is not int or not 0 <= self.public_l1_wait_ms <= 3000:
            raise ValueError("ROUTER_PUBLIC_L1_WAIT_MS must be an integer from 0 to 3000")
        if (
            type(self.formal_signature_max_bytes) is not int
            or self.formal_signature_max_bytes not in FORMAL_SIGNATURE_LIMITS
        ):
            raise ValueError("PMEV_FORMAL_SIGNATURE_MAX_BYTES must be 16384 or 65536")

        seen = set(active)
        if not isinstance(self.status_targets, tuple):
            raise ValueError("invalid ROUTER_STATUS_TARGETS")
        for item in self.status_targets:
            if not isinstance(item, tuple) or len(item) != 2:
                raise ValueError("invalid ROUTER_STATUS_TARGETS entry")
            target, token = item
            if not isinstance(target, Target) or target in seen or not valid_token(token):
                raise ValueError("invalid or duplicate ROUTER_STATUS_TARGETS entry")
            if token == self.terminal_token:
                raise ValueError("terminal notifications require a separate credential")
            seen.add(target)

        # Even different channels must agree on who receives traffic at an origin.
        centers: dict[str, str] = {}
        for target in seen:
            if centers.setdefault(target.origin, target.center_id) != target.center_id:
                raise ValueError("conflicting center IDs for one upstream origin")

    def target(self, backend: str) -> Target:
        for target in self._targets:
            if target.backend == backend:
                return target
        raise ValueError("invalid upstream backend")

    def history_token(
        self, backend: str, origin: str | None, center_id: str | None
    ) -> str | None:
        for target, token in self.status_targets:
            if (backend, origin, center_id) == (target.backend, target.origin, target.center_id):
                return token
        return None

    @property
    def protect_primary(self) -> bool:
        # Switching off the canary must not inadvertently remove the limits
        # on the old fleet. Keep the three limits set during drain.
        return self.auto_draft or any((
            self.primary_max_drafts, self.primary_drafts_per_minute, self.primary_queue_stop,
        ))

    @staticmethod
    def offer_is_current(sample: dict[str, Any] | None, now: float) -> bool:
        """Only snapshots from the active reader can use local clock allowances."""
        if type(sample) is not dict:
            # PoolReader imports the router. Do not import a module inside a claim.
            cls = getattr(sys.modules.get("pmev_pool"), "_Snapshot", None)
            return (
                type(sample) is cls and callable(sample._current)
                and cls.is_fresh(sample, now) is True
            )
        start, end = sample.get("as_of_ms"), sample.get("valid_until_ms")
        return (
            type(start) is int and type(end) is int
            and 0 <= start < end <= 2**63 - 1 and end - start <= 30_000
            and start / 1000 <= now < end / 1000
        )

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

        def url(name: str, alias: str, default: str) -> str:
            # Leave input intact for the same validation as direct construction.
            return os.environ.get(name, os.environ.get(alias, default))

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
            primary_url=url("PRIMARY_URL", "PRIMARY_VERIFIER_URL", cls.primary_url),
            beta_url=url("BETA_URL", "PMEV_BETA_URL", cls.beta_url),
            beta_dag_url=url("BETA_DAG_URL", "PMEV_BETA_DAG_URL", cls.beta_dag_url),
            inbound_submit_token=_env_first("ROUTER_SUBMIT_TOKEN") or None,
            primary_submit_token=_env_first("PRIMARY_SUBMIT_TOKEN") or None,
            beta_submit_token=_env_first("BETA_SUBMIT_TOKEN") or None,
            beta_dag_submit_token=_env_first("BETA_DAG_SUBMIT_TOKEN") or None,
            max_body_bytes=max_body,
            forward_timeout_secs=timeout,
            retention_secs=retention_secs,
            primary_center_id=os.environ.get("PRIMARY_CENTER_ID", cls.primary_center_id),
            beta_center_id=os.environ.get("BETA_CENTER_ID", cls.beta_center_id),
            beta_dag_center_id=os.environ.get("BETA_DAG_CENTER_ID", cls.beta_dag_center_id),
            status_targets=_parse_status_targets(os.environ.get("ROUTER_STATUS_TARGETS", "[]")),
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
    center_id: str | None = None
    generation: str | None = None
    pool_id: str | None = None
    envelope: str | None = None
    lane: str | None = None

    def matches(self, target: Target) -> bool:
        return (
            self.backend == target.backend
            and self.origin == target.origin
            and self.center_id == target.center_id
        )

    def same_owner(self, other: Route | None) -> bool:
        return (
            other is not None
            and self.backend == other.backend
            and self.binding == other.binding
            and self.origin == other.origin
            and self.center_id == other.center_id
            and self.generation == other.generation
            and self.pool_id == other.pool_id
            and self.envelope == other.envelope
            and self.lane == other.lane
        )

    @classmethod
    def from_row(
        cls, backend: str, binding: str | None, phase: str,
        origin: str | None, center_id: str | None, generation: str | None,
        pool_id: str | None = None, envelope: str | None = None, lane: str | None = None,
    ) -> Route:
        if backend == "beta":
            backend = BACKEND_BETA_LEAN
        if backend not in (BACKEND_PRIMARY, BACKEND_BETA_LEAN, BACKEND_BETA_DAG):
            raise sqlite3.DatabaseError("unrecognized route backend")
        if phase not in (
            "pending", "accepted", "unsent", "retryable", "retryable_sync",
            "probing", "probe_failed",
        ):
            raise sqlite3.DatabaseError("unrecognized route phase")
        if binding is not None and (not isinstance(binding, str) or not binding.strip()):
            raise sqlite3.DatabaseError("invalid route binding")
        if phase == "unsent" and (
            not re.fullmatch(r"[0-9a-f]{64}", binding or "")
            or (generation is not None and (origin is None or center_id is None))
        ):
            # Never let a damaged row authorize a Host refund.
            raise sqlite3.DatabaseError("missing unsent request binding")
        if generation is not None and (
            not isinstance(generation, str) or not re.fullmatch(r"[0-9a-f]{32}", generation)
        ):
            raise sqlite3.DatabaseError("invalid route generation")
        if lane not in (None, "auto", "trial", "draft", "baseline", "probe"):
            raise sqlite3.DatabaseError("unrecognized route lane")
        if envelope is not None and (
            not isinstance(envelope, str) or not re.fullmatch(r"[0-9a-f]{64}", envelope)
        ):
            raise sqlite3.DatabaseError("invalid route envelope")
        # Older routers could record a disabled trial with an empty pool ID.
        if pool_id not in (None, "") and not _valid_pool_id(pool_id):
            raise sqlite3.DatabaseError("invalid route pool")
        # Missing admission evidence must never downgrade a poll to a regular lookup.
        admission = lane in ("auto", "trial") or (
            backend == BACKEND_BETA_LEAN and pool_id is not None
        )
        if phase in ("pending", "accepted") and admission and (
            backend != BACKEND_BETA_LEAN or not pool_id or envelope is None
        ):
            raise sqlite3.DatabaseError("invalid admission route")
        # Partial history reserves the ID but cannot match an authorized target.
        try:
            if origin is not None:
                origin = _normalize_origin(origin)
            if center_id is not None:
                center_id = _center_id(center_id)
        except ValueError:
            raise sqlite3.DatabaseError("invalid route owner") from None
        return cls(backend, binding, phase, origin, center_id, generation, pool_id, envelope, lane)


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
                row[1].lower()
                for row in self._conn.execute("PRAGMA table_info(beta_routes)").fetchall()
            }
            # Never infer the owner of a historical ID from today's configuration.
            for name, definition in (
                ("backend", "TEXT NOT NULL DEFAULT 'beta_lean'"),
                ("binding", "TEXT"),
                ("phase", "TEXT NOT NULL DEFAULT 'pending'"),
                ("origin", "TEXT"),
                ("center_id", "TEXT"),
                ("generation", "TEXT"),
                ("probe_started_at", "REAL"),
                ("pool_id", "TEXT"), ("envelope", "TEXT"), ("lane", "TEXT"),
                ("environment", "TEXT"), ("primary_at", "REAL"), ("terminal", "TEXT"),
                ("completed_at", "REAL"), ("uncertain", "INTEGER"),
            ):
                if name not in cols:
                    self._conn.execute(f"ALTER TABLE beta_routes ADD COLUMN {name} {definition}")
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
            # Keep legacy three-column health writes valid. Source timestamps can
            # lead this machine and cannot date a local pause or observation.
            self._conn.execute(
                """CREATE TABLE IF NOT EXISTS rollout_clock (
                   pool_id TEXT PRIMARY KEY, paused_ms INTEGER NOT NULL,
                   pause_order INTEGER NOT NULL, observed_ms INTEGER NOT NULL)"""
            )
            self._conn.execute(
                """INSERT INTO rollout_clock (pool_id, paused_ms, pause_order, observed_ms)
                   SELECT pool_id, ?, ?, 0 FROM rollout_health WHERE healthy < 3
                   ON CONFLICT(pool_id) DO NOTHING""",
                (int(time.time() * 1000), round(time.monotonic() * 1_000_000_000)),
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
                   started_wall REAL NOT NULL, deadline_wall REAL NOT NULL, generation TEXT)"""
            )
            wait_cols = {
                row[1].lower() for row in self._conn.execute("PRAGMA table_info(route_waits)")
            }
            if "generation" not in wait_cols:
                self._conn.execute("ALTER TABLE route_waits ADD COLUMN generation TEXT")
            self._expire_waits()

    def _finish_wait(self, request_id: str, pool_id: str, phase: str) -> None:
        # All callers hold BEGIN IMMEDIATE. A stale waiter must never revoke
        # or reacquire a committed send, even if its deadline has passed.
        if phase not in ("pending", "unsent"):
            raise ValueError("invalid wait transition")
        changed = self._conn.execute(
            """UPDATE beta_routes SET phase=? WHERE request_id=? AND pool_id=?
               AND backend=? AND lane='trial' AND phase='retryable' AND terminal IS NULL
               AND (generation IS NOT NULL OR ?='unsent')
               AND EXISTS (SELECT 1 FROM route_waits w WHERE w.request_id=beta_routes.request_id
                           AND w.pool_id=beta_routes.pool_id AND w.generation IS beta_routes.generation)""",
            (phase, request_id, pool_id, BACKEND_BETA_LEAN, phase),
        )
        if changed.rowcount != 1 or self._conn.execute(
            """DELETE FROM route_waits WHERE request_id=? AND pool_id=?
               AND EXISTS (SELECT 1 FROM beta_routes r WHERE r.request_id=route_waits.request_id
                           AND r.pool_id=route_waits.pool_id AND r.generation IS route_waits.generation
                           AND r.phase=?)""",
            (request_id, pool_id, phase),
        ).rowcount != 1:
            raise sqlite3.DatabaseError("lost pre-send wait")

    def _expire_waits(self, request_id: str | None = None) -> None:
        # Startup and new reservations sweep all pools. A promotion must not
        # spend its last millisecond expiring unrelated waits after checking time.
        scope = " AND w.request_id=:request_id" if request_id is not None else ""
        # Missing admission evidence cannot establish non-delivery. Keep such
        # slots for reconciliation, without blocking cleanup of intact pairs.
        # Local processes share a monotonic clock. Also bound wall time so a
        # reboot or a rollback before either start cannot prolong a wait.
        expired = self._conn.execute(
            """SELECT w.request_id, w.pool_id FROM route_waits w JOIN beta_routes r
               ON r.request_id=w.request_id AND r.pool_id=w.pool_id AND r.generation IS w.generation
               WHERE r.backend=:backend AND r.lane='trial' AND r.phase='retryable' AND r.terminal IS NULL
               AND length(r.binding)=64 AND length(r.envelope)=64 AND r.origin IS NOT NULL
               AND (r.generation IS NULL OR r.center_id IS NOT NULL)
               AND typeof(w.token_hash)='blob' AND length(w.token_hash)=32
               AND NOT (w.started_mono <= :mono AND :mono < w.deadline_mono
                    AND w.started_wall <= :wall AND :wall < w.deadline_wall)""" + scope,
            {"backend": BACKEND_BETA_LEAN, "request_id": request_id,
             "mono": time.monotonic(), "wall": time.time()},
        ).fetchall()
        for request_id, pool_id in expired:
            self._finish_wait(request_id, pool_id, "unsent")

    def record(self, request_id: str, backend: str, now: float | None = None) -> None:
        """Reserve a legacy ID without authorizing queries or replacing its owner."""
        ts = time.time() if now is None else now
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO beta_routes
                    (request_id, backend, created_at, phase, binding, origin,
                     center_id, generation, probe_started_at)
                VALUES (?, ?, ?, 'pending', NULL, NULL, NULL, NULL, NULL)
                ON CONFLICT(request_id) DO NOTHING
                """,
                (request_id, backend, ts),
            )

    def _read(self, request_id: str) -> Route | None:
        # Read both markers in one snapshot. A retryable primary retains its
        # original retry policy, and a beta row alone can never grant a wait.
        cursor = self._conn.execute(
            """SELECT backend, binding, phase, origin, center_id, generation, pool_id, envelope, lane,
                      CASE WHEN backend=? AND lane='trial' AND phase='retryable' AND terminal IS NULL
                           THEN EXISTS (SELECT 1 FROM route_waits w
                                        WHERE w.request_id=r.request_id AND w.pool_id=r.pool_id
                                          AND w.generation IS r.generation)
                           ELSE 0 END
               FROM beta_routes r WHERE request_id=?""",
            (BACKEND_BETA_LEAN, request_id),
        )
        try:
            row = cursor.fetchone()
        except sqlite3.OperationalError:
            # SQLite's UTF-8 decoding errors can include the offending value.
            raise sqlite3.DatabaseError("unreadable route row") from None
        if row is None:
            return None
        route = Route.from_row(*row[:9])
        return dataclasses.replace(route, phase="waiting") if row[9] else route

    def _current(self, request_id: str) -> Route | None:
        route = self._read(request_id)
        if route and route.phase == "waiting":
            if not self._conn.in_transaction:
                self._conn.execute("BEGIN IMMEDIATE")
            self._expire_waits(request_id)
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

    _PROBE_GENERATION = re.compile(r"[0-9a-f]{12}4[0-9a-f]{3}[89ab][0-9a-f]{15}")

    def begin_status(
        self, request_id: str, timeout_secs: float, primary: Target
    ) -> tuple[Route | None, bool]:
        """Return a known route or reserve a first lookup on the current primary."""
        if primary.backend != BACKEND_PRIMARY:
            return None, False
        probe_phases = ("probing", "probe_failed")
        if request_id.startswith("pmformal-"):
            # A poll can race the first trial claim. Never occupy the ID on PMV.
            prior = self.get(request_id)
            if prior and prior.backend == BACKEND_BETA_LEAN and prior.phase not in probe_phases:
                return prior, False
            return None, False
        deadline = time.monotonic() + timeout_secs
        while True:
            with self._lock, self._conn:
                prior = self._read(request_id)
                if prior and prior.phase not in probe_phases:
                    return prior, False

                # A different process may have completed a probe or claimed a send.
                self._conn.execute("BEGIN IMMEDIATE")
                prior = self._read(request_id)
                now = time.time()
                available = prior is None
                if prior:
                    if prior.phase not in probe_phases:
                        return prior, False
                    if (
                        prior.binding is not None
                        or prior.pool_id is not None
                        or prior.envelope is not None
                        or prior.lane is not None
                        or not prior.matches(primary)
                        or not self._PROBE_GENERATION.fullmatch(prior.generation or "")
                    ):
                        return None, False
                    row = self._conn.execute(
                        """SELECT probe_started_at FROM beta_routes
                           WHERE request_id = ? AND terminal IS NULL""",
                        (request_id,),
                    ).fetchone()
                    if row is None:
                        return None, False
                    started = row[0]
                    if not isinstance(started, (int, float)) or not 0 <= started < float("inf"):
                        return None, False
                    expired = started < now - max(60, 2 * timeout_secs)
                    available = prior.phase == "probe_failed" or expired
                if available:
                    # Renew in place, preserving both created_at and the original target.
                    probe = Route(
                        primary.backend, None, "probing", primary.origin,
                        primary.center_id, uuid.uuid4().hex,
                    )
                    result = self._conn.execute(
                        """INSERT INTO beta_routes
                           (request_id, backend, created_at, binding, phase, origin, center_id,
                            generation, probe_started_at)
                           VALUES (?, ?, ?, NULL, 'probing', ?, ?, ?, ?)
                           ON CONFLICT(request_id) DO UPDATE SET phase = 'probing',
                             generation = excluded.generation,
                             probe_started_at = excluded.probe_started_at""",
                        (
                            request_id, probe.backend, now, probe.origin, probe.center_id,
                            probe.generation, now,
                        ),
                    )
                    if result.rowcount != 1:
                        raise sqlite3.DatabaseError("failed to reserve status probe")
                    return probe, True
            if time.monotonic() >= deadline:
                return None, False
            time.sleep(0.025)

    def finish_status(self, request_id: str, probe: Route, status: int) -> bool:
        """Commit a validated result only while the exact read-only probe still owns the ID."""
        if (
            request_id.startswith("pmformal-")
            or probe.phase != "probing"
            or probe.pool_id is not None
            or probe.envelope is not None
            or probe.lane is not None
            or probe.backend != BACKEND_PRIMARY
            or probe.binding is not None
            or not self._PROBE_GENERATION.fullmatch(probe.generation or "")
        ):
            return False
        if status == 404:
            sql = "DELETE FROM beta_routes"
        elif status == 200:
            sql = "UPDATE beta_routes SET phase = 'pending'"
        else:
            sql = "UPDATE beta_routes SET phase = 'probe_failed'"
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            return self._conn.execute(
                sql + """ WHERE request_id = ? AND phase = 'probing' AND binding IS NULL
                          AND backend = ? AND origin = ? AND center_id = ? AND generation = ?
                          AND pool_id IS NULL AND envelope IS NULL AND lane IS NULL
                          AND terminal IS NULL AND probe_started_at BETWEEN 0 AND ?""",
                (
                    request_id, probe.backend, probe.origin, probe.center_id, probe.generation,
                    sys.float_info.max,
                ),
            ).rowcount == 1

    def claim(
        self,
        request_id: str,
        binding: str,
        request: dict[str, Any],
        select_backend: Callable[
            [sqlite3.Connection, float], tuple[Target, str, str | None, str | None]
        ],
        primary: Target,
        *,
        retry_phase: str | None = None,
        send_allowed: bool = True,
        wait_token: bytes | None = None,
        wait_deadline: float | None = None,
        auto_current: Callable[[], bool] | None = None,
        primary_current: Callable[[], tuple[bool, bool]] | None = None,
        trial_current: Callable[[float], bool] | None = None,
    ) -> tuple[Route, bool]:
        """Claim one send or one pre-send wait. Only pending authorizes I/O."""
        envelope = _envelope_hash(request)
        environment = request.get("environment_id")
        wait_start = (time.time(), time.monotonic()) if wait_deadline is not None else None
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            prior = self._current(request_id)
            if prior is not None:
                # Reacquire only the bound primary. Never repeat admission or
                # charge a draft allowance on a synchronous or V4 retry.
                if not (
                    send_allowed and retry_phase in ("retryable", "retryable_sync")
                    and prior.phase == retry_phase
                    and prior.binding is not None and prior.binding == binding
                    and prior.envelope in (None, envelope)
                    and prior.lane is None and prior.pool_id is None
                    and primary.backend == BACKEND_PRIMARY and prior.matches(primary)
                ):
                    return prior, False
                route = dataclasses.replace(prior, phase="pending", generation=uuid.uuid4().hex)
                # Imported retries may have a NULL generation and a URL with
                # an explicit default port. _read matched its canonical form.
                result = self._conn.execute(
                    """UPDATE beta_routes SET phase='pending', origin=?, generation=?
                       WHERE request_id=? AND binding=? AND phase=? AND generation IS ?
                       AND terminal IS NULL""",
                    (route.origin, route.generation, request_id, binding,
                     prior.phase, prior.generation),
                )
                if result.rowcount != 1:
                    return prior, False
                return route, True

            if request_id.startswith("pmformal-") and self._conn.execute(
                "SELECT 1 FROM route_waits WHERE request_id=?", (request_id,),
            ).fetchone():
                raise sqlite3.DatabaseError("missing wait route")
            now = time.time()
            target, phase, pool_id, lane = select_backend(self._conn, now)
            if not send_allowed:
                phase = retry_phase or "unsent"
            elif phase not in ("pending", "unsent", "waiting"):
                raise sqlite3.DatabaseError("invalid initial route phase")
            generation = uuid.uuid4().hex
            if phase == "waiting":
                if not (
                    send_allowed and lane == "trial" and target.backend == BACKEND_BETA_LEAN
                    and re.fullmatch(r"pmformal-[0-9a-f]{64}", request_id)
                    and isinstance(binding, str) and re.fullmatch(r"[0-9a-f]{64}", binding)
                    and _valid_pool_id(pool_id)
                    and isinstance(environment, str) and environment.strip()
                    and isinstance(wait_token, bytes) and len(wait_token) == 16
                    and wait_start is not None and wait_deadline is not None
                ):
                    raise sqlite3.DatabaseError("invalid pre-send wait")
                self._expire_waits()
                wall, mono = time.time(), time.monotonic()
                # A competing request has its own durable unsent assignment.
                # Its ID cannot acquire a later slot or be rerouted on retry.
                if not (
                    wait_start[0] <= now <= wall
                    and wait_start[1] <= mono < wait_deadline <= mono + 3
                ):
                    phase = "unsent"
                elif self._conn.execute(
                    """INSERT INTO route_waits
                       (request_id,pool_id,generation,token_hash,started_mono,deadline_mono,
                        started_wall,deadline_wall)
                       VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(pool_id) DO NOTHING""",
                    (request_id, pool_id, generation, hashlib.sha256(wait_token).digest(),
                     mono, wait_deadline, wall, wall + (wait_deadline - mono)),
                ).rowcount != 1:
                    if not self._conn.execute(
                        "SELECT 1 FROM route_waits WHERE pool_id=? AND request_id<>?",
                        (pool_id, request_id),
                    ).fetchone():
                        raise sqlite3.DatabaseError("failed to acquire pre-send wait")
                    phase = "unsent"
            route = Route(
                target.backend, binding, phase, target.origin, target.center_id, generation,
                pool_id=pool_id, envelope=envelope, lane=lane,
            )
            # Older routers answer retryable locally with uncommitted=false
            # and can retry only PRIMARY. Store this marker for beta trials
            # with the slot in the same transaction, so even old status
            # readers cannot probe an upstream while the request is waiting.
            stored_phase = "retryable" if phase == "waiting" else phase
            charge_primary = (
                route.backend == BACKEND_PRIMARY and phase == "pending" and lane is not None
            )
            result = self._conn.execute(
                """INSERT INTO beta_routes
                   (request_id, backend, created_at, binding, phase, origin, center_id, generation,
                    pool_id, envelope, lane, environment, primary_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                (request_id, route.backend, now, binding, stored_phase, route.origin, route.center_id,
                 route.generation, pool_id, envelope, lane,
                 environment if isinstance(environment, str) else None,
                 now if charge_primary else None),
            )
            if result.rowcount != 1:
                raise sqlite3.DatabaseError("failed to acquire send claim")
            # The INSERT and the quota queries can outlast the selected offer.
            # Leave the transaction before retrying so no provisional counts leak.
            if lane == "auto" and (auto_current is None or not auto_current()):
                raise _AutoOfferChanged
            if charge_primary and primary_current is not None:
                allowed, healthy = primary_current()
                if allowed:
                    return route, True
                # A normal poll can invalidate the charge without being an outage.
                if not healthy and pool_id is not None:
                    self._reset_pool(pool_id)
                changed = self._conn.execute(
                    """UPDATE beta_routes SET phase='unsent', primary_at=NULL,
                              lane=CASE WHEN lane='baseline' THEN 'draft' ELSE lane END
                       WHERE request_id=? AND generation=? AND backend='primary'
                         AND phase='pending' AND lane=? AND terminal IS NULL""",
                    (request_id, generation, lane),
                )
                if changed.rowcount != 1:
                    raise sqlite3.DatabaseError("lost primary draft claim")
                return dataclasses.replace(
                    route, phase="unsent", lane="draft" if lane == "baseline" else lane,
                ), False
            if route.backend == BACKEND_BETA_LEAN and lane == "trial" and phase == "pending":
                return self._check_trial(request_id, route, trial_current)
            return route, phase in ("waiting", "pending")

    def _check_trial(
        self, request_id: str, route: Route, trial_current: Callable[[float], bool] | None,
        window: tuple[float, float, float, float] | None = None,
    ) -> tuple[Route, bool]:
        """Check a newly written, still uncommitted trial after all admission writes."""
        guard = """ WHERE request_id=? AND binding=? AND backend=? AND origin=? AND center_id=?
                    AND generation=? AND pool_id=? AND envelope=? AND lane='trial' AND phase=?
                    AND terminal IS NULL AND NOT EXISTS (
                        SELECT 1 FROM route_waits w WHERE w.request_id=beta_routes.request_id)"""
        owner = (
            request_id, route.binding, route.backend, route.origin, route.center_id,
            route.generation, route.pool_id, route.envelope,
        )

        def stored(phase: str) -> bool:
            return self._conn.execute(
                "SELECT 1 FROM beta_routes" + guard, (*owner, phase),
            ).fetchone() is not None

        if not stored("pending"):
            raise sqlite3.DatabaseError("lost trial claim")
        current = trial_current is None or trial_current(time.time()) is True
        if window is not None:
            # Promotion removed the slot. Its original cutoffs still apply until
            # this decision, but never revoke a claim once it has committed.
            start_wall, end_wall, start_mono, end_mono = window
            wall, mono = time.time(), time.monotonic()
            current = current and start_wall <= wall < end_wall and start_mono <= mono < end_mono
        if current:
            return route, True
        if self._conn.execute(
            "UPDATE beta_routes SET phase='unsent'" + guard, (*owner, "pending"),
        ).rowcount != 1 or not stored("unsent"):
            raise sqlite3.DatabaseError("lost trial claim")
        return dataclasses.replace(route, phase="unsent"), False

    def resolve_wait(
        self, request_id: str, owner: Route, *, wait_token: bytes,
        ready: Callable[[float], bool] | None = None,
        trial_current: Callable[[float], bool] | None = None,
    ) -> tuple[Route, bool]:
        """Recheck cached admission under the write lock, or abandon if ready is omitted."""
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            route = self._current(request_id)
            if route is None:
                raise sqlite3.DatabaseError("missing wait route")
            if not (
                route.phase == "waiting" and route == owner
                and route.backend == BACKEND_BETA_LEAN and route.lane == "trial"
                and route.origin and route.center_id and route.generation
                and route.pool_id and route.envelope
                and re.fullmatch(r"[0-9a-f]{64}", route.binding or "")
            ):
                return route, False
            # A journal reader cannot recover the original holder's capability.
            if not isinstance(wait_token, bytes) or len(wait_token) != 16:
                return route, False
            window = self._conn.execute(
                """SELECT started_wall, deadline_wall, started_mono, deadline_mono FROM route_waits
                   WHERE request_id=? AND pool_id=? AND generation IS ? AND token_hash=?""",
                (request_id, route.pool_id, route.generation, hashlib.sha256(wait_token).digest()),
            ).fetchone()
            if window is None:
                return route, False
            if not all(isinstance(value, (int, float)) for value in window):
                raise sqlite3.DatabaseError("invalid wait window")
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
            route = dataclasses.replace(route, phase=phase)
            if phase == "pending":
                return self._check_trial(request_id, route, trial_current, window)
            return route, False

    def transition(
        self, request_id: str, owner: Route, *, phase: str,
        primary: Target | None = None, rollout: Rollout | None = None,
    ) -> Route:
        """Only the original sender may finalize or transfer its pending claim."""
        if owner.phase != "pending":
            raise sqlite3.DatabaseError("lost send claim")
        if phase == "fallback":
            # Only admitted drafts (or the direct draft test hook) can
            # transfer. Trial jobs can never acquire a primary claim.
            if not (
                owner.backend == BACKEND_BETA_LEAN and not request_id.startswith("pmformal-")
                and primary is not None and primary.backend == BACKEND_PRIMARY
                and (
                    (owner.lane == "auto" and owner.pool_id and rollout is not None)
                    or (owner.lane is None and owner.pool_id is None)
                )
            ):
                raise ValueError("invalid route transfer")
        elif phase not in ("accepted", "unsent") and not (
            phase in ("retryable", "retryable_sync") and owner.backend == BACKEND_PRIMARY
            and owner.lane is None and owner.pool_id is None
        ):
            raise ValueError("invalid route transition")

        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            window = None
            if phase == "fallback" and rollout is not None:
                window = rollout.pressure.window
            now = time.time()
            if window is not None:
                assert rollout is not None
                if not rollout.primary_room(self._conn, now, window):
                    phase = "unsent"
            # A terminal notification may beat its ACK. Only that same
            # generation's ACK may still complete, without reopening the slot.
            guard = """ WHERE request_id=? AND binding=? AND phase='pending'
                        AND backend=? AND origin=? AND center_id=? AND generation=?
                        AND pool_id IS ? AND envelope IS ? AND lane IS ?
                        AND (terminal IS NULL OR ?='accepted')"""
            expected = (
                request_id, owner.binding, owner.backend, owner.origin, owner.center_id,
                owner.generation, owner.pool_id, owner.envelope, owner.lane, phase,
            )
            # Remember the previous outage before a transfer clears it.
            resolved_pool = None
            if (
                owner.lane == "auto" and owner.pool_id and phase in ("fallback", "unsent")
                and self._conn.execute(
                    "SELECT 1 FROM beta_routes WHERE request_id=? AND uncertain=1",
                    (request_id,),
                ).fetchone()
            ):
                resolved_pool = owner.pool_id
            if phase == "fallback" and primary is not None:
                if window is not None:
                    self._conn.execute("SAVEPOINT transfer")
                updated = Route(
                    primary.backend, owner.binding, "pending", primary.origin, primary.center_id,
                    uuid.uuid4().hex, envelope=owner.envelope, lane="draft",
                )
                result = self._conn.execute(
                    """UPDATE beta_routes SET backend=?, origin=?, center_id=?, generation=?,
                       pool_id=NULL, lane='draft', primary_at=?, uncertain=NULL""" + guard,
                    (primary.backend, primary.origin, primary.center_id,
                     updated.generation, now, *expected),
                )
            else:
                updated = dataclasses.replace(owner, phase=phase)
                result = self._conn.execute(
                    "UPDATE beta_routes SET phase=?" + guard, (phase, *expected)
                )
            if result.rowcount != 1:
                raise sqlite3.DatabaseError("lost send claim")
            if resolved_pool:
                self._reset_pool(resolved_pool)
            if phase == "fallback" and window is not None:
                # A primary poll can change while the transfer is being written.
                # Never count this tentative row twice or repeat beta admission.
                assert rollout is not None
                allowed, healthy = rollout.primary_check(window, now, time.time)
                if not allowed:
                    self._conn.execute("ROLLBACK TO transfer")
                    result = self._conn.execute(
                        "UPDATE beta_routes SET phase='unsent'" + guard, expected,
                    )
                    if result.rowcount != 1:
                        raise sqlite3.DatabaseError("lost fallback claim")
                    if owner.pool_id and (resolved_pool or not healthy):
                        self._reset_pool(owner.pool_id)
                    updated = dataclasses.replace(owner, phase="unsent")
                self._conn.execute("RELEASE transfer")
            return updated

    def _reset_pool(self, pool_id: str) -> None:
        self._conn.execute("DELETE FROM rollout_stage WHERE pool_id=?", (pool_id,))
        previous = self._conn.execute(
            "SELECT paused_ms, pause_order, observed_ms FROM rollout_clock WHERE pool_id=?",
            (pool_id,),
        ).fetchone()
        # The wall high-water mark and the local ordering of this pause are
        # independent. A backwards clock step must not revive cached offers.
        paused = int(time.time() * 1000)
        if previous:
            paused = max(paused, previous[0], previous[2])
        order = round(time.monotonic() * 1_000_000_000)
        health = self._conn.execute(
            """INSERT INTO rollout_health (pool_id, sample_ms, healthy) VALUES (?,?,0)
               ON CONFLICT(pool_id) DO UPDATE SET healthy=0,
                   sample_ms=MAX(sample_ms,excluded.sample_ms)""",
            (pool_id, paused),
        )
        clock = self._conn.execute(
            """INSERT OR REPLACE INTO rollout_clock (pool_id, paused_ms, pause_order, observed_ms)
               VALUES (?,?,?,0)""",
            (pool_id, paused, order),
        )
        if health.rowcount != 1 or clock.rowcount != 1:
            raise sqlite3.DatabaseError("failed to record pool pause")

    def pause_pool(self, pool_id: str, *, stale_only: bool = False) -> None:
        """Persist monitor outages even if no request arrived during the gap."""
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            if stale_only:
                row = self._conn.execute(
                    """SELECT CASE WHEN h.healthy=0 THEN c.paused_ms ELSE c.observed_ms END
                       FROM rollout_health h LEFT JOIN rollout_clock c USING (pool_id)
                       WHERE h.pool_id=?""",
                    (pool_id,),
                ).fetchone()
                # A new pool has no progress to discard. An older journal with
                # progress but no local observation cannot prove it is recent.
                if row is None:
                    return
                local_ms = row[0]
                now_ms = int(time.time() * 1000)
                if type(local_ms) is int and 0 < local_ms <= now_ms <= local_ms + 30_000:
                    return
            self._reset_pool(pool_id)

    def _pause(self, request_id: str, pool_id: str) -> None:
        result = self._conn.execute(
            """UPDATE beta_routes SET uncertain=1 WHERE request_id=? AND lane='auto'
               AND pool_id=? AND terminal IS NULL AND phase IN ('pending','accepted')""",
            (request_id, pool_id),
        )
        if result.rowcount == 1:
            self._reset_pool(pool_id)

    def uncertain(self, request_id: str, owner: Route) -> None:
        if owner.lane != "auto" or not owner.pool_id or owner.phase not in ("pending", "accepted"):
            return
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            # A late poll can race a transfer. Compare normalized owners
            # under the writer lock, including legacy NULL generations.
            if owner.same_owner(self._read(request_id)):
                self._pause(request_id, owner.pool_id)

    def record_terminal(self, request_id: str, envelope: str, terminal: str) -> int:
        with self._lock, self._conn:
            self._conn.execute("BEGIN IMMEDIATE")
            row = self._conn.execute(
                """SELECT phase, envelope, terminal, lane, pool_id, uncertain
                   FROM beta_routes WHERE request_id=?""",
                (request_id,),
            ).fetchone()
            if row is None:
                return 404
            phase, digest, previous, lane, pool_id, uncertain = row
            # Trial jobs use the Host's verified decision journal.
            if (
                phase not in ("pending", "accepted") or digest != envelope
                or lane == "trial" or request_id.startswith("pmformal-")
            ):
                return 409
            if previous is not None:
                return 200 if previous == terminal else 409
            completed_at = time.time()
            # Require three samples newer than resolution of an outage. A
            # stalled pending claim can also pause the pool before any poll.
            resolving = bool(lane == "auto" and pool_id and (
                uncertain or terminal not in ("passed", "failed")
                or (phase == "pending" and self._conn.execute(
                    "SELECT 1 FROM rollout_health WHERE pool_id=? AND healthy=0", (pool_id,),
                ).fetchone())
            ))
            result = self._conn.execute(
                """UPDATE beta_routes SET completed_at=?, terminal=?,
                       uncertain=CASE WHEN ? THEN 1 ELSE uncertain END
                   WHERE request_id=? AND terminal IS NULL""",
                (completed_at, terminal, resolving, request_id),
            )
            if result.rowcount != 1:
                raise sqlite3.DatabaseError("failed to record terminal")
            if resolving:
                self._reset_pool(pool_id)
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
        # read(n) can return a short body at EOF without raising IncompleteRead.
        # Even valid JSON cannot confirm a send until the declared body is complete.
        if max_response is not None and resp.length:
            raise UpstreamUnreachableError("incomplete response", uncommitted=False)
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

    def _lane_token(self, backend: str) -> str | None:
        if backend == BACKEND_BETA_DAG:
            return self.config.beta_dag_submit_token
        if backend == BACKEND_BETA_LEAN:
            return self.config.beta_submit_token
        return self.config.primary_submit_token

    def _missing_credential(self, backend: str, incoming_auth: str | None) -> bool:
        # Older configurations reused the inbound or Lean credential. Do not
        # silently send anonymously and leave the ID pending after a 401.
        inherited = incoming_auth or (backend == BACKEND_BETA_DAG and self.config.beta_submit_token)
        return bool(inherited and not self._lane_token(backend))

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
            LOG.error("route registry unavailable")
            return _json_error_reply(503, "route_store_unavailable", uncommitted=False)

    def _forward(
        self,
        backend: str,
        method: str,
        path: str,
        body: bytes | None,
        incoming_auth: str | None,
        *,
        owner: Route | None = None,
        explicit: bool = False,
        admission_pool: str | None = None,
        status_timeout: float | None = None,
        send_deadline: float | None = None,
    ) -> UpstreamReply:
        target = self.config.target(backend)
        status = (method, path) == ("POST", "/v1/status")
        # Primary baseline rows carry a pool for metrics only.
        owner_pool = owner.pool_id if owner and backend == BACKEND_BETA_LEAN else None
        if (backend, method, path) == (BACKEND_PRIMARY, "GET", "/v1/stats") or (
            owner and owner.matches(target)
        ):
            origin = target.origin
            if self._missing_credential(backend, incoming_auth):
                return _json_error_reply(503, "route_unavailable", uncommitted=False)
            token = self._lane_token(backend)
            # Draining an existing pool requires no fresh capacity sample.
            if owner_pool is not None and (
                not token or not owner_pool or owner_pool != self.config.pool_id
                or (self.pools and not self.pools.has_origin(owner_pool, origin))
            ):
                return _json_error_reply(503, "route_unavailable", uncommitted=False)
        elif status and owner and owner.backend == backend and owner.origin is not None:
            origin = owner.origin
            token = self.config.history_token(backend, origin, owner.center_id)
            # An explicit status grant can outlive sampling at the old origin.
            # A stats credential never grants access to a historical route.
            if not token or (
                owner_pool is not None and self.pools
                and self.pools.pool_for_origin(origin) not in (None, owner_pool)
            ):
                return _json_error_reply(503, "route_unavailable", uncommitted=False)
        else:
            # A configuration mismatch is never evidence of a refundable send.
            return _json_error_reply(503, "route_unavailable", uncommitted=False)

        extra = {"X-ProofMesh-Verifier-Channel": "pmev"} if explicit else {}
        if admission_pool is not None:
            if (
                (method, path) != ("POST", "/v1/enqueue-lean")
                or not owner_pool or admission_pool != owner_pool
                or owner is None or owner.lane != ("trial" if explicit else "auto")
            ):
                return _json_error_reply(503, "route_unavailable", uncommitted=False)
            path = "/v1/admit-lean"
            extra["X-ProofMesh-Pool-Id"] = admission_pool
            if explicit:
                extra["X-ProofMesh-Public-L1"] = "1"
        elif owner_pool is not None and not status:
            return _json_error_reply(503, "route_unavailable", uncommitted=False)

        bounded = status_timeout is not None or admission_pool is not None
        timeout = status_timeout or self.config.forward_timeout_secs
        if send_deadline is not None:
            timeout = min(timeout, _remaining_send_time(send_deadline))
        return forward_http(
            method=method,
            url=f"{origin}{path}",
            body=body,
            auth_header=f"Bearer {token}" if token else None,
            timeout_secs=timeout,
            extra_req_headers=extra or None,
            bounded_exchange=bounded,
            max_response=262_144 if bounded else None,
            **({"send_deadline": send_deadline} if send_deadline is not None else {}),
        )

    def _wait_for_public_l1(
        self, request_id: str, owner: Route, token: bytes, deadline: float,
        ready: Callable[[float], bool],
    ) -> tuple[Route, bool]:
        # Poll only the background reader's cache, outside the journal lock.
        # A promising sample must still survive a fresh check under the writer lock.
        first = True
        before, wall = time.monotonic(), time.time()
        while (remaining := deadline - before) > 0:
            # Leave room for one check even if the entire budget (or what
            # remains after acquiring the journal) fits in a single tick.
            time.sleep(min(0.1, remaining / 2 if first else remaining))
            first = False
            after, now = time.monotonic(), time.time()
            if not before <= after < deadline or now < wall:
                break
            if ready(now):
                current, claimed = self.store.resolve_wait(
                    request_id, owner, wait_token=token, ready=ready, trial_current=ready,
                )
                if current != owner:
                    # The short cutoff governs promotion under the writer lock.
                    # Once committed, only the overall send deadline applies.
                    return current, claimed
            before, wall = time.monotonic(), time.time()
            if before < after or wall < now:
                break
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
        request = parsed if path == "/v1/enqueue" else parsed["request"]
        explicit = channel == "pmev"
        lean = path == "/v1/enqueue-lean"
        draft = not explicit and request.get("capability") == "lean4:l1-draft"
        trial = request_id.startswith("pmformal-")
        policy = self.admit_draft
        config = self.config
        primary = config.target(BACKEND_PRIMARY)
        backend = BACKEND_BETA_LEAN if trial or (explicit and lean) else (
            BACKEND_BETA_DAG if path == "/v1/enqueue-dag" else BACKEND_PRIMARY
        )
        send_allowed = not self._missing_credential(backend, incoming_auth)
        pool = config.pool_id
        local_rejection = None
        longest_signature_bytes = 0

        started = time.monotonic() if trial and config.public_l1_wait_ms else None
        wall_started = time.time() if started is not None else None
        last_wall, last_mono = wall_started, started
        wait_token = wait_deadline = send_deadline = None
        first_ms = None
        if started is not None:
            send_deadline = started + config.forward_timeout_secs
            wait_deadline = min(started + config.public_l1_wait_ms / 1000, send_deadline)
            wait_token = os.urandom(16)

        def trial_eligible(offer: dict[str, Any] | None, now: float) -> bool:
            current = self.config
            return bool(
                current.public_l1 and (started is None or current.public_l1_wait_ms)
                and longest_signature_bytes <= current.formal_signature_max_bytes
                and current.pool_id == pool
                and current.target(BACKEND_BETA_LEAN) == config.target(BACKEND_BETA_LEAN)
                and current.inbound_submit_token == config.inbound_submit_token
                and current.beta_submit_token == config.beta_submit_token
                and not self._missing_credential(BACKEND_BETA_LEAN, incoming_auth)
                and offer and current.offer_is_current(offer, now)
                and offer["pool_id"] == pool
                and offer.get("l1_environment") == request.get("environment_id")
                and offer["review_ready"] and offer["shared_free"] > 0
            )

        def trial_offer(now: float) -> dict[str, Any] | None:
            nonlocal last_wall, last_mono
            pools = self.pools
            if not (
                (last_wall is None or last_wall <= now)
                and pools and pool and pools.has_origin(pool, config.beta_url)
            ):
                return None
            sample = pools.snapshot(pool)
            # A narrower policy can still cover the same declaration. Recheck
            # the actual size and the pinned credentials after reading the cache.
            active = self.config
            checked_at = time.time()
            if not (
                sample and checked_at >= now and trial_eligible(sample, checked_at)
                and pools.has_origin(pool, config.beta_url)
                and active is self.config and pools is self.pools
            ):
                return None
            mono = time.monotonic()
            if last_mono is not None and not last_mono <= mono:
                return None
            if send_deadline is not None and not mono < send_deadline < float("inf"):
                return None
            last_wall, last_mono = checked_at, mono
            return sample

        def trial_current(now: float) -> bool:
            sample = trial_offer(now)
            return bool(
                sample and (first_ms is None or sample["as_of_ms"] > first_ms)
                and sample["formal_compute"]["free"] > 0
                and sample["formal_compute"]["members"] > 0
            )

        def trial_phase(now: float) -> str:
            nonlocal first_ms
            sample = trial_offer(now)
            if not sample:
                return "unsent"
            formal = sample["formal_compute"]
            if (
                wait_deadline is not None and last_mono is not None and last_mono < wait_deadline
                and formal["free"] == formal["members"] == 0
            ):
                first_ms = sample["as_of_ms"]
                return "waiting"
            return "pending" if formal["free"] > 0 and formal["members"] > 0 else "unsent"

        sample: dict[str, Any] | None = None
        reader: PoolReader | None = None
        last_read = 0.0
        primary_window: tuple[float, float, int] | None = None

        def read_offer() -> tuple[dict[str, Any] | None, tuple[float, float, int], float]:
            nonlocal sample, reader, last_read
            assert self.rollout is not None
            reader = self.pools
            sample = reader.snapshot(pool) if reader else None
            window = self.rollout.pressure.window
            checked_at = time.time()
            if checked_at < last_read or reader is not self.pools:
                sample = None
            last_read = max(last_read, checked_at)
            return sample, window, last_read

        def primary_current() -> tuple[bool, bool]:
            assert self.rollout and primary_window is not None
            allowed, healthy = self.rollout.primary_check(primary_window, last_read, time.time)
            if not allowed and retries < 2:
                raise _AutoOfferChanged
            return allowed, healthy

        def auto_current() -> bool:
            # An identical refresh is usable only if the new generation itself
            # still satisfies all local deadlines on the same reader.
            if self.rollout is None:
                return False
            current = reader.snapshot(pool) if reader else None
            window = self.rollout.pressure.window
            checked_at = time.time()
            return bool(
                reader is self.pools and sample is not None
                and checked_at >= last_read and current == sample
                and self.config is config and self.config.auto_draft
                and self.rollout.offer_is_current(current, checked_at, window)
            )

        def select_backend(
            db: sqlite3.Connection, now: float,
        ) -> tuple[Target, str, str | None, str | None]:
            # Only a new ID reaches this callback, under the claim write lock.
            # A preflight error cannot reclassify a prior send, even after a restart.
            nonlocal local_rejection, longest_signature_bytes, primary_window, last_read
            env = request.get("environment_id")
            valid_env = trial and isinstance(env, str) and bool(env.strip())
            trial_shape = (
                trial and config.public_l1 and explicit and lean and send_allowed
                and re.fullmatch(r"pmformal-[0-9a-f]{64}", request_id)
                and request.get("capability") == "lean4:l1"
                and parsed.get("allow_sorry", False) is False
                and _is_small_l1(parsed)
                and (started is None or valid_env)
            )
            if explicit and lean:
                signatures = parsed.get("signatures")
                imports = parsed.get("allowed_imports")
                if request.get("capability") in ("lean4:l1", "lean4:l1-draft") and (
                    not isinstance(signatures, list) or not signatures
                    or any(not isinstance(s, str) or not s.strip() or "\0" in s for s in signatures)
                ):
                    local_rejection = "PMEV L1 requires nonblank signatures without NUL"
                elif isinstance(signatures, list):
                    limit = PMEV_SIGNATURE_LIMIT
                    if (
                        trial_shape and valid_env and request.get("bench_id") == "lean4-proof"
                        and len(signatures) == 1
                    ):
                        # A change while acquiring the lock can only narrow the limit.
                        limit = min(
                            config.formal_signature_max_bytes, self.config.formal_signature_max_bytes,
                        )
                    longest_signature_bytes = max(
                        (len(s.encode("utf-8")) for s in signatures if isinstance(s, str)),
                        default=0,
                    )
                    if longest_signature_bytes > limit:
                        local_rejection = f"PMEV signature exceeds {limit} UTF-8 bytes"
                    elif len(signatures) > 128:
                        local_rejection = "PMEV accepts at most 128 signatures"
                if not local_rejection:
                    if (
                        longest_signature_bytes > PMEV_SIGNATURE_LIMIT
                        and imports is not None and not isinstance(imports, list)
                    ):
                        local_rejection = "PMEV allowed_imports must be a list or null"
                    elif isinstance(imports, list) and (
                        any(not isinstance(m, str) or len(m.encode("utf-8")) > 256 for m in imports)
                        or len(set(imports)) > 256
                    ):
                        local_rejection = (
                            "PMEV allowed_imports exceeds 256 modules or 256 bytes per name"
                        )
                    elif trial and len(body) > PMEV_ADMISSION_BODY_LIMIT:
                        local_rejection = (
                            f"PMEV admission body exceeds {PMEV_ADMISSION_BODY_LIMIT} bytes"
                        )

            if trial:
                phase = trial_phase(now) if trial_shape and not local_rejection else "unsent"
                return config.target(BACKEND_BETA_LEAN), phase, pool or None, "trial"
            if explicit:
                phase = "unsent" if local_rejection else "pending"
                return self.config.target(backend), phase, None, None
            if not draft:
                return primary, "pending", None, None

            eligible = (
                lean and send_allowed
                and (policy is not None or (self.config.auto_draft and _is_small_l1(parsed)))
                and not self._missing_credential(BACKEND_BETA_LEAN, incoming_auth)
                and _is_shared_draft(parsed)
            )
            if eligible and policy is not None:
                offer = self.pools.snapshot(pool) if self.pools else None
                if (not offer or offer.get("l1_environment") == env) and policy(parsed) is True:
                    return self.config.target(BACKEND_BETA_LEAN), "pending", None, None
            if not self.config.terminal_token:
                return primary, "pending", None, None

            # Synchronous auto-close probes have no settlement outbox. Charge
            # the primary minute and queue budgets without holding a draft slot.
            lane = "probe" if request.get("bench_id") == "lean4-auto-close" else "draft"
            owner_pool = None
            if self.rollout:
                primary_window = None
                last_read = max(last_read, now)
                if eligible:
                    choice = self.rollout.choose(db, now, request["environment_id"], read_offer)
                    if choice is not None:
                        lane, owner_pool = choice, pool
                if lane == "auto" and retries >= 2:
                    # Continuous changes consume one opportunity and still
                    # respect the primary queue, minute and concurrency limits.
                    lane = "baseline"
                if lane == "auto":
                    return config.target(BACKEND_BETA_LEAN), "pending", owner_pool, lane
                primary_window = self.rollout.pressure.window
                # A new poll cannot see a charge backdated to the start of the
                # transaction. Re-select within the same bounded retry budget.
                if retries < 2 and now < primary_window[1] <= time.time():
                    raise _AutoOfferChanged
                if not self.rollout.primary_room(db, now, primary_window):
                    return primary, "unsent", owner_pool, lane
            return primary, "pending", owner_pool, lane

        # Only an exact, bound request can reclaim a retry on its original primary.
        retry_phase = None
        if resume:
            retry_phase = "retryable_sync"
        elif (
            not explicit
            and re.fullmatch(r"v4-[0-9a-f]{48}", request_id)
            and request.get("capability") != "lean4:l1-draft"
        ):
            retry_phase = "retryable"
        retries = 0
        while True:
            try:
                route, claimed = self.store.claim(
                    request_id, binding, request, select_backend, primary,
                    retry_phase=retry_phase, send_allowed=send_allowed,
                    wait_token=wait_token, wait_deadline=wait_deadline,
                    auto_current=auto_current if self.rollout else None,
                    primary_current=primary_current if self.rollout else None,
                    trial_current=trial_current if trial else None,
                )
                break
            except _AutoOfferChanged:
                retries += 1
        if claimed and route.phase == "waiting":
            assert wait_token is not None and wait_deadline is not None and first_ms is not None
            owner = route

            def ready(now: float) -> bool:
                active, pools = self.config, self.pools
                target = active.target(BACKEND_BETA_LEAN)
                if not (
                    active.public_l1 and active.public_l1_wait_ms and pools
                    and active.inbound_submit_token == config.inbound_submit_token
                    and active.beta_submit_token == config.beta_submit_token
                    and not self._missing_credential(BACKEND_BETA_LEAN, incoming_auth)
                    and owner.matches(target) and owner.pool_id == pool == active.pool_id
                ):
                    return False
                return trial_current(now) and active is self.config and pools is self.pools

            route, claimed = self._wait_for_public_l1(
                request_id, owner, wait_token, wait_deadline, ready,
            )
        if not claimed or route.phase != "pending":
            if route.binding is None:
                return _unavailable(route.backend, request_id)
            if route.binding != binding:
                return _json_error_reply(409, "request_conflict")
            if route.phase == "accepted":
                ack = {"request_id": request_id, "status": "replayed"}
                return UpstreamReply(200, json.dumps(ack).encode())
            if local_rejection and route.phase == "unsent":
                return _json_error_reply(
                    400, "invalid_request", local_rejection, uncommitted=True, request_id=request_id,
                )
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")

        while True:
            admission = route.pool_id if (
                route.backend == BACKEND_BETA_LEAN and route.lane in ("auto", "trial")
            ) else None
            try:
                reply = self._forward(
                    route.backend, "POST", path, body, incoming_auth, owner=route,
                    explicit=explicit, admission_pool=admission,
                    **({"send_deadline": send_deadline} if send_deadline is not None else {}),
                )
            except UpstreamUnreachableError as exc:
                if route.lane == "auto":
                    self.store.uncertain(request_id, route)
                if not exc.uncommitted:
                    return _unavailable(route.backend, request_id)
            else:
                if admission:
                    if not _sealed_refusal(reply, request_id, admission, body):
                        if reply.status not in (200, 201, 202):
                            if route.lane == "auto":
                                self.store.uncertain(request_id, route)
                            return _unavailable(route.backend, request_id)
                        break
                # The direct PMEV API checks queue capacity before insertion.
                # This response never authorizes a transfer out of a pool.
                elif not (
                    route.backend in (BACKEND_BETA_LEAN, BACKEND_BETA_DAG)
                    and reply.status == 503
                    and reply.content_type == "application/json"
                    and reply.body == b'{"error":"queue_capacity_exceeded"}'
                ):
                    break

            # Zero bytes sent or a definitive refusal. Only an automatically
            # admitted draft (including the direct test hook) may change owner.
            if (
                draft and not trial and route.backend == BACKEND_BETA_LEAN
                and (route.lane == "auto" or (policy is not None and route.lane is None))
                and primary == self.config.target(BACKEND_PRIMARY)
                and not self._missing_credential(BACKEND_PRIMARY, incoming_auth)
            ):
                route = self.store.transition(
                    request_id, route, phase="fallback", primary=primary, rollout=self.rollout,
                )
                if route.phase == "unsent":
                    return _unavailable(route.backend, request_id, unsent=True)
                continue
            if retry_phase and route.matches(primary):
                self.store.transition(request_id, route, phase=retry_phase)
                return _unavailable(route.backend, request_id)
            self.store.transition(request_id, route, phase="unsent")
            return _unavailable(route.backend, request_id, unsent=True)

        if reply.status == 429:
            # Only the exact direct PMV draft refusal can release this slot.
            try:
                error = _json_object(reply.body)
            except (ValueError, RecursionError):
                return _unavailable(route.backend, request_id)
            if error.get("error") == "draft_queue_capacity_exceeded":
                if route.backend == BACKEND_PRIMARY and lean and draft and len(error) == 1:
                    self.store.transition(request_id, route, phase="unsent")
                    return _unavailable(route.backend, request_id, unsent=True)
                return _unavailable(route.backend, request_id)
        if 400 <= reply.status < 500:
            # Admission has already handled every non-ACK above. On direct
            # enqueue the Host treats input errors as definitive. Forward
            # only the pinned Edge ApiError replies, never a generic proxy
            # error. None of these responses permits transfer to PRIMARY.
            if explicit and lean and reply.status in (400, 413, 422):
                if (
                    reply.content_type.partition(";")[0].strip().lower() != "application/json"
                    or (reply.status, reply.body) not in (
                        (400, b'{"error":"invalid_request"}'),
                        (413, b'{"error":"payload_too_large"}'),
                        (422, b'{"error":"invalid_request"}'),
                        (422, b'{"error":"scope_mismatch"}'),
                    )
                ):
                    return _unavailable(route.backend, request_id)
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
        if route.lane == "auto":
            self.store.uncertain(request_id, route)
        return _unavailable(route.backend, request_id)

    @staticmethod
    def _valid_status(
        reply: UpstreamReply, request_id: str, probe: bool, *, admission: Route | None = None
    ) -> bool:
        try:
            if reply.status == 404:
                # Only a direct verifier miss can release a new probe.
                return (
                    probe
                    and reply.content_type.partition(";")[0].strip().lower() == "application/json"
                    and _json_object(reply.body) == {"error": "not_found"}
                )
            if reply.status != 200:
                return admission is None and reply.status < 500
            view = _json_object(reply.body)
            request = view.get("request", view)
            if (
                not isinstance(request, dict)
                or request.get("request_id") != request_id
                or view.get("request_id", request_id) != request_id
            ):
                return False
            # Check the frozen admission envelope before forwarding the status.
            # Full receipt verification remains with the Host.
            return admission is None or (
                "request" in view
                and view.get("state") in ("queued", "leased", "completed", "exhausted")
                and _envelope_hash(request) == admission.envelope
            )
        except (ValueError, RecursionError):
            return False

    def _handle_status(
        self, request_id: str, body: bytes, incoming_auth: str | None
    ) -> UpstreamReply:
        primary = self.config.target(BACKEND_PRIMARY)
        can_probe = not self._missing_credential(BACKEND_PRIMARY, incoming_auth)
        if request_id.startswith("pmformal-"):
            # A polling Host may arrive before the trial send is registered.
            # Never reserve this ID for a legacy primary probe.
            route, probe = self.store.get(request_id), False
            if route is None or route.backend != BACKEND_BETA_LEAN:
                return _unavailable(BACKEND_BETA_LEAN, request_id)
        elif can_probe:
            route, probe = self.store.begin_status(
                request_id, self.config.forward_timeout_secs, primary
            )
        else:
            # Historical targets have independent status credentials.
            route, probe = self.store.get(request_id), False
        if route is None:
            return _unavailable(BACKEND_PRIMARY, request_id)
        if route.phase == "retryable_sync":
            # Only a bound, resumable approval on the current primary can
            # report its durable zero-byte failure as a local miss.
            if (
                can_probe and route.matches(primary)
                and APPROVAL_ID.fullmatch(request_id)
                and re.fullmatch(r"[0-9a-f]{64}", route.binding or "")
            ):
                return _json_error_reply(404, "not_found")
            return _unavailable(route.backend, request_id)
        if probe:
            if route.phase != "probing" or not route.matches(primary):
                return _unavailable(route.backend, request_id)
        elif route.phase not in ("pending", "accepted"):
            return _unavailable(route.backend, request_id, unsent=route.phase == "unsent")

        # Primary baselines also carry a pool ID, solely for latency comparisons.
        limited = route.backend == BACKEND_BETA_LEAN and bool(route.pool_id)
        if limited and not self._admission_polls.acquire(blocking=False):
            return _unavailable(route.backend, request_id)
        try:
            reply = self._forward(
                route.backend, "POST", "/v1/status", body, incoming_auth, owner=route,
                status_timeout=min(2, self.config.forward_timeout_secs) if limited else None,
            )
        except UpstreamUnreachableError:
            reply = _unavailable(route.backend, request_id)
        finally:
            if limited:
                self._admission_polls.release()

        if not self._valid_status(reply, request_id, probe, admission=route if limited else None):
            if limited:
                # The store rechecks ownership and settlement under the writer lock.
                self.store.uncertain(request_id, route)
            reply = _unavailable(route.backend, request_id)

        if probe:
            if not self.store.finish_status(request_id, route, reply.status):
                return _unavailable(route.backend, request_id)
        else:
            # A transfer or retry may have committed while HTTP was in flight.
            current = self.store.get(request_id)
            if (
                current is None
                or current.phase not in ("pending", "accepted")
                or not route.same_owner(current)
            ):
                return _unavailable(route.backend, request_id)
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
            self.close_connection = True
            self._send_reply(
                _json_error_reply(
                    413,
                    "payload_too_large",
                    f"request body ({content_len} bytes) exceeds {max_bytes} byte limit",
                )
            )
            self._finish_oversized_request(content_len)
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

    def _finish_oversized_request(self, content_len: int) -> None:
        # A close racing an in-flight body can reset the connection and lose
        # the 413 on Windows. Send the response and FIN first, then discard
        # only a bounded prefix, even for a slow sender or a huge declared size.
        try:
            self.wfile.flush()
            self.connection.shutdown(socket.SHUT_WR)
            remaining = min(content_len, 64 * 1024)
            deadline = time.monotonic() + 0.1
            while remaining:
                timeout = deadline - time.monotonic()
                if timeout <= 0:
                    break
                self.connection.settimeout(timeout)
                chunk = self.rfile.read1(remaining)
                if not chunk:
                    break
                remaining -= len(chunk)
        except OSError:
            pass  # The client has gone away or the read budget expired.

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
    with ExitStack() as cleanup:
        store = RouteStore(config.db_path, retention_secs=config.retention_secs)
        cleanup.callback(store.close)
        pools = pressure = rollout = None

        def pause() -> None:
            store.pause_pool(config.pool_id)

        on_failure = pause if config.auto_draft else None
        if _env_first("ROUTER_PMEV_POOLS"):
            from pmev_pool import PoolReader

            pools = PoolReader.from_env(on_failure=on_failure, start=False)
            if pools is not None:
                cleanup.callback(pools.close)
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

            pressure = PrimaryPressure(
                read_queue, config.primary_queue_stop, on_failure=on_failure, start=False,
            )
            cleanup.callback(pressure.close)
            rollout = Rollout(config, pressure)

        # Validate authentication, pool membership and budgets, then bind the
        # listener before any monitor can send credentials to an upstream.
        app = PmevGrayRouterApp(config, store, pools=pools, rollout=rollout)
        server = PmevGrayHTTPServer((config.bind_host, config.bind_port), app)
        cleanup.callback(server.server_close)
        if config.auto_draft:
            store.pause_pool(config.pool_id, stale_only=True)
        if pools is not None:
            pools.start()
        if pressure is not None:
            pressure.start()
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
    return 0


if __name__ == "__main__":
    sys.exit(main())
