"""Unit, in-memory PG harness, and live PostgreSQL 16 tests for SQLite -> PG migration."""

from __future__ import annotations

import copy
import json
import os
import re
import sqlite3
from collections.abc import Sequence
from contextlib import closing
from decimal import Decimal
from pathlib import Path
from typing import Any

import psycopg
import pytest

from proofmesh import goldbach_policy, migrations
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema
from scripts import migrate_sqlite_to_pg as mig

# ---------------------------------------------------------------------------
# Realistic SQLite fixture builder (mirrors legacy ProofMesh team.sqlite3)
# ---------------------------------------------------------------------------


LEGACY_SQLITE_DDL = """
CREATE TABLE github_devices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    github_id INTEGER NOT NULL,
    name TEXT NOT NULL,
    role TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    UNIQUE(github_id, name, role)
);
CREATE TABLE github_members (
    github_id INTEGER PRIMARY KEY,
    login TEXT NOT NULL,
    member_id TEXT COLLATE NOCASE NOT NULL UNIQUE,
    roles TEXT NOT NULL,
    joined_at REAL NOT NULL,
    legacy_blocked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE github_audit (
    id INTEGER PRIMARY KEY,
    actor TEXT NOT NULL,
    action TEXT NOT NULL,
    github_id INTEGER,
    member_id TEXT,
    at REAL NOT NULL
);
CREATE TABLE invite_codes (
    invite_id TEXT PRIMARY KEY,
    code_hash TEXT NOT NULL UNIQUE,
    code_hint TEXT NOT NULL,
    role TEXT NOT NULL,
    roles TEXT NOT NULL DEFAULT '[]',
    max_uses INTEGER NOT NULL DEFAULT 1,
    uses_count INTEGER NOT NULL DEFAULT 0,
    expires_at REAL,
    created_by TEXT,
    created_at REAL NOT NULL,
    revoked_at REAL,
    note TEXT NOT NULL DEFAULT ''
);
CREATE TABLE member_tokens (
    token_id TEXT PRIMARY KEY,
    token_hash TEXT NOT NULL UNIQUE,
    token_hint TEXT NOT NULL,
    member_id TEXT NOT NULL,
    role TEXT NOT NULL,
    roles TEXT NOT NULL DEFAULT '[]',
    invite_id TEXT REFERENCES invite_codes(invite_id),
    created_by TEXT,
    created_at REAL NOT NULL,
    revoked_at REAL,
    last_used_at REAL
);
CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    module_name TEXT NOT NULL,
    frozen_statement TEXT NOT NULL,
    imports TEXT NOT NULL,
    backend TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'ACTIVE',
    merged_source TEXT,
    merge_error TEXT,
    merge_version INTEGER NOT NULL DEFAULT 0,
    allowed_imports TEXT NOT NULL DEFAULT '[]',
    trusted_module_versions TEXT NOT NULL DEFAULT '{}',
    shared_prelude TEXT NOT NULL DEFAULT '',
    overlay_pins TEXT NOT NULL DEFAULT '{}',
    owner_planner TEXT,
    co_planners TEXT NOT NULL DEFAULT '[]',
    priority INTEGER NOT NULL DEFAULT 10,
    tags TEXT NOT NULL DEFAULT '[]',
    dispatch_enabled INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE task_notes (
    note_id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    node_id TEXT,
    author_member TEXT NOT NULL,
    author_role TEXT NOT NULL,
    kind TEXT NOT NULL,
    authority TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE TABLE nodes (
    node_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    parent_node_id TEXT REFERENCES nodes(node_id),
    statement TEXT NOT NULL,
    imports TEXT NOT NULL,
    version INTEGER NOT NULL DEFAULT 1,
    replan_count INTEGER NOT NULL DEFAULT 0,
    dispatch_paused INTEGER NOT NULL DEFAULT 0,
    pause_reason TEXT NOT NULL DEFAULT '',
    pause_category TEXT NOT NULL DEFAULT '',
    dispatch_pause_origin TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'OPEN',
    difficulty TEXT NOT NULL DEFAULT 'normal',
    min_tier TEXT,
    preferred_tier TEXT,
    claimed_by TEXT,
    model_family TEXT,
    harness TEXT,
    lease_expires_at REAL,
    initial_activity_deadline_at REAL,
    lease_epoch INTEGER NOT NULL DEFAULT 0,
    verified_body TEXT,
    glue_proof TEXT,
    draft_checkpoint TEXT,
    contributor TEXT,
    first_false_family TEXT,
    first_false_version INTEGER,
    verified_helpers TEXT NOT NULL DEFAULT '',
    glue_helpers TEXT NOT NULL DEFAULT '',
    model_id TEXT NOT NULL DEFAULT 'unknown',
    harness_version TEXT NOT NULL DEFAULT 'unknown',
    session_deadline_at REAL,
    max_verify_attempts INTEGER,
    verify_attempts_used INTEGER NOT NULL DEFAULT 0,
    token_budget INTEGER,
    planner_guidance TEXT NOT NULL DEFAULT '',
    depends_on TEXT NOT NULL DEFAULT '[]',
    hypothesis_changes TEXT
);
CREATE TABLE node_edges (
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    parent_id TEXT NOT NULL REFERENCES nodes(node_id),
    child_id TEXT NOT NULL REFERENCES nodes(node_id),
    UNIQUE(task_id, parent_id, child_id)
);
CREATE TABLE node_summary_changes (
    change_id INTEGER PRIMARY KEY AUTOINCREMENT,
    node_id TEXT NOT NULL UNIQUE REFERENCES nodes(node_id) ON DELETE CASCADE,
    task_id TEXT NOT NULL
);
CREATE TABLE exploration_settings (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    enabled INTEGER NOT NULL DEFAULT 0,
    max_active INTEGER NOT NULL,
    draft_limit INTEGER NOT NULL,
    drafts_used INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE explorations (
    work_id INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES exploration_settings(task_id),
    node_id TEXT NOT NULL REFERENCES nodes(node_id),
    version INTEGER NOT NULL,
    direction TEXT NOT NULL,
    delegated_by TEXT NOT NULL,
    planner_agent TEXT NOT NULL,
    assigned_to TEXT,
    operations TEXT NOT NULL,
    minutes INTEGER NOT NULL,
    token_budget INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'OPEN',
    operator TEXT,
    agent TEXT,
    epoch INTEGER NOT NULL DEFAULT 0,
    expires_at REAL,
    deadline REAL,
    claimed_budget INTEGER,
    lease_tokens_used INTEGER NOT NULL DEFAULT 0,
    tokens_used INTEGER NOT NULL DEFAULT 0,
    created_at REAL NOT NULL
);
CREATE TABLE exploration_events (
    event_id INTEGER PRIMARY KEY,
    work_id INTEGER NOT NULL REFERENCES explorations(work_id),
    operator TEXT NOT NULL,
    agent TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    kind TEXT NOT NULL,
    content TEXT NOT NULL,
    target_work INTEGER REFERENCES explorations(work_id),
    source_event INTEGER REFERENCES exploration_events(event_id),
    decision_id INTEGER,
    candidate TEXT,
    tokens_used INTEGER,
    created_at REAL NOT NULL
);
CREATE TABLE proposal_attempts (
    member_key TEXT NOT NULL,
    created_at REAL NOT NULL
);
CREATE TABLE contribution_sessions (
    session_id INTEGER PRIMARY KEY,
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    node_id TEXT NOT NULL REFERENCES nodes(node_id),
    node_version INTEGER NOT NULL DEFAULT 1,
    lease_epoch INTEGER NOT NULL DEFAULT 0,
    agent_id TEXT NOT NULL,
    member_key TEXT NOT NULL,
    model_id TEXT NOT NULL DEFAULT 'unknown',
    model_family TEXT NOT NULL DEFAULT 'unknown',
    harness TEXT NOT NULL DEFAULT 'unknown',
    harness_version TEXT NOT NULL DEFAULT 'unknown',
    started_at REAL NOT NULL,
    last_activity_at REAL NOT NULL,
    ended_at REAL,
    active_seconds REAL NOT NULL DEFAULT 0,
    verify_calls INTEGER NOT NULL DEFAULT 0,
    compile_ms INTEGER NOT NULL DEFAULT 0,
    saved_checkpoint INTEGER NOT NULL DEFAULT 0,
    reported_input_tokens INTEGER NOT NULL DEFAULT 0,
    reported_output_tokens INTEGER NOT NULL DEFAULT 0,
    reported_total_tokens INTEGER NOT NULL DEFAULT 0,
    outcome TEXT NOT NULL DEFAULT 'ACTIVE'
);
CREATE TABLE verifier_workers (
    worker_id TEXT PRIMARY KEY,
    trusted INTEGER NOT NULL DEFAULT 0,
    member_id TEXT,
    backend TEXT NOT NULL,
    worker_version TEXT NOT NULL DEFAULT 'unknown',
    max_concurrency INTEGER NOT NULL DEFAULT 1,
    active_jobs INTEGER NOT NULL DEFAULT 0,
    capabilities TEXT NOT NULL DEFAULT '{}',
    last_heartbeat_at REAL NOT NULL,
    memory_tier TEXT NOT NULL DEFAULT '8g',
    available_memory_bytes INTEGER,
    jobs_completed INTEGER NOT NULL DEFAULT 0,
    jobs_failed INTEGER NOT NULL DEFAULT 0,
    jobs_failed_env INTEGER NOT NULL DEFAULT 0,
    jobs_failed_resource INTEGER NOT NULL DEFAULT 0,
    jobs_failed_transport INTEGER NOT NULL DEFAULT 0,
    total_compile_ms INTEGER NOT NULL DEFAULT 0,
    expired_leases INTEGER NOT NULL DEFAULT 0,
    last_expiry_at REAL,
    cooldown_until REAL,
    cooldown_reason TEXT,
    cooldown_note TEXT,
    cooldown_level INTEGER NOT NULL DEFAULT 0,
    env_streak INTEGER NOT NULL DEFAULT 0,
    health_reset_at REAL,
    selfcheck_interval REAL,
    selfcheck_id TEXT,
    selfcheck_at REAL,
    selfcheck_due_at REAL,
    selfcheck_ok INTEGER,
    selfcheck_result TEXT,
    selfcheck_state TEXT,
    selfcheck_challenge TEXT,
    manual_cooldown_until REAL
);
CREATE TABLE verifier_inventory_parts (
    worker_id TEXT NOT NULL REFERENCES verifier_workers(worker_id) ON DELETE CASCADE,
    batch_id TEXT NOT NULL,
    part INTEGER NOT NULL,
    total INTEGER NOT NULL,
    backend TEXT NOT NULL,
    trusted INTEGER NOT NULL,
    inventory BLOB NOT NULL,
    expires_at REAL NOT NULL,
    PRIMARY KEY(worker_id, part)
);
CREATE TABLE verifier_admissions (
    token_hash TEXT PRIMARY KEY,
    member_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    tier TEXT NOT NULL,
    baseline_id TEXT NOT NULL,
    image TEXT NOT NULL,
    expires_at REAL NOT NULL
);
CREATE TABLE certificate_jobs (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id) ON DELETE CASCADE,
    merge_version INTEGER NOT NULL,
    source_sha256 TEXT NOT NULL,
    baseline_id TEXT NOT NULL,
    baseline_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'QUEUED',
    created_at REAL NOT NULL,
    worker_id TEXT,
    worker_admission TEXT,
    lease_epoch INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    lease_expires_at REAL,
    diagnostic TEXT,
    overlay_modules TEXT NOT NULL DEFAULT '[]',
    required_imports TEXT NOT NULL DEFAULT '[]',
    overlay_profile TEXT,
    required_profile TEXT,
    required_modules TEXT NOT NULL DEFAULT '[]',
    artifact BLOB,
    artifact_sha256 TEXT,
    dependency_json TEXT,
    image TEXT
);
CREATE TABLE global_notices (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    publisher TEXT NOT NULL,
    request_key TEXT NOT NULL,
    audience TEXT NOT NULL,
    body TEXT NOT NULL,
    level TEXT NOT NULL,
    public INTEGER NOT NULL,
    action TEXT NOT NULL,
    task_id TEXT REFERENCES tasks(task_id),
    created_at REAL NOT NULL,
    starts_at REAL NOT NULL,
    expires_at REAL,
    deadline REAL,
    revoked_at REAL,
    revoked_by TEXT,
    UNIQUE(publisher, request_key)
);
CREATE TABLE global_receipts (
    notice_id INTEGER REFERENCES global_notices(id),
    member TEXT NOT NULL,
    delivered_at REAL NOT NULL,
    acknowledged_at REAL,
    PRIMARY KEY(notice_id, member)
);
CREATE TABLE legacy_scratch (
    k TEXT PRIMARY KEY,
    v TEXT
);
"""


def build_realistic_sqlite_db(path: Path) -> Path:
    """Create a realistic legacy ProofMesh SQLite fixture covering hard edge cases."""
    conn = sqlite3.connect(path)
    try:
        # Disable FK checks while inserting child-before-parent rows to ensure
        # the migration script itself must order self-referential rows properly.
        conn.execute("PRAGMA foreign_keys = OFF")
        conn.executescript(LEGACY_SQLITE_DDL)

        conn.execute(
            "INSERT INTO github_devices(id, github_id, name, role, token_hash) "
            "VALUES (5, 1001, 'laptop', 'planner', 'th_dev_5')"
        )
        conn.execute(
            "INSERT INTO github_members(github_id, login, member_id, roles, joined_at, legacy_blocked) "
            "VALUES (1001, 'alice-gh', 'Alice', '[\"planner\",\"prover\"]', 1700000000.5, 0)"
        )
        conn.execute(
            "INSERT INTO github_audit(id, actor, action, github_id, member_id, at) "
            "VALUES (100, 'lead', 'bind', 1001, 'Alice', 1700000001.25)"
        )
        conn.execute(
            "INSERT INTO invite_codes(invite_id, code_hash, code_hint, role, roles, max_uses, uses_count, created_at, note) "
            "VALUES ('inv-1', 'ch_1', 'abc***', 'prover', '[\"prover\"]', 10, 1, 1700000002.0, '欢迎 — \"quoted\" ''single''')"
        )
        conn.execute(
            "INSERT INTO member_tokens(token_id, token_hash, token_hint, member_id, role, roles, invite_id, created_at) "
            "VALUES ('tok-1', 'th_1', 'xyz***', 'Alice', 'prover', '[\"prover\"]', 'inv-1', 1700000003.0)"
        )
        conn.execute(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, "
            "merged_source, merge_version, priority, tags, dispatch_enabled) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                "task-alpha",
                "Conjectures.Demo.EvenSumBound",
                "theorem even_sum (n : Nat) : n + n = 2 * n",
                '["Mathlib"]',
                "mock",
                "ACTIVE",
                None,
                0,
                50,
                '["demo","中文标签"]',
                1,
            ),
        )
        conn.execute(
            "INSERT INTO tasks(task_id, module_name, frozen_statement, imports, backend, status, "
            "merged_source, merge_version, priority, tags, dispatch_enabled) "
            "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (
                "Task_Beta",
                "Conjectures.Demo.Beta",
                "theorem beta : True := trivial -- 'quote' & $$dollar$$",
                "[]",
                "mock",
                "MERGED",
                "theorem beta : True := trivial\n",
                2,
                10,
                "[]",
                0,
            ),
        )

        # Insert nodes intentionally CHILD-BEFORE-PARENT and with mixed-case/punctuation PKs
        # to verify both self-FK ordering AND binary/C collation parity!
        nodes_rows = [
            ("node_leaf", "task-alpha", "node-mid", "theorem leaf : 1 + 1 = 2", "[]", "OPEN", "normal"),
            ("node-mid", "task-alpha", "Node-Root", "theorem mid : True", "[]", "DECOMPOSED", "hard"),
            ("Node-Root", "task-alpha", None, "theorem root : True -- 引理 'α'", "[]", "DECOMPOSED", "normal"),
            ("node-2", "Task_Beta", None, "theorem b : True", "[]", "VERIFIED", "chore"),
        ]
        for nid, tid, pid, stmt, imp, status, diff in nodes_rows:
            conn.execute(
                "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports, status, difficulty) "
                "VALUES (?, ?, ?, ?, ?, ?, ?)",
                (nid, tid, pid, stmt, imp, status, diff),
            )

        conn.execute(
            "INSERT INTO node_edges(task_id, parent_id, child_id) VALUES "
            "('task-alpha', 'Node-Root', 'node-mid'), "
            "('task-alpha', 'node-mid', 'node_leaf')"
        )
        conn.execute(
            "INSERT INTO node_summary_changes(change_id, node_id, task_id) VALUES "
            "(10, 'Node-Root', 'task-alpha'), "
            "(11, 'node-mid', 'task-alpha'), "
            "(25, 'node_leaf', 'task-alpha')"
        )

        # Autoincrement PKs with gaps to verify setval >= MAX(pk).
        conn.execute(
            "INSERT INTO task_notes(note_id, task_id, node_id, author_member, author_role, kind, authority, content, created_at) "
            "VALUES (1, 'task-alpha', 'Node-Root', 'Alice', 'planner', 'proof_idea', 'planner', 'First note\nline2', 1700000010.0), "
            "(42, 'task-alpha', NULL, 'Alice', 'planner', 'mathlib_tip', 'planner', 'Gap ID = 42 🚀', 1700000020.5)"
        )

        # Self-referential exploration_events inserted child-before-parent.
        conn.execute(
            "INSERT INTO exploration_settings(task_id, enabled, max_active, draft_limit, drafts_used) "
            "VALUES ('task-alpha', 1, 4, 20, 2)"
        )
        conn.execute(
            "INSERT INTO explorations(work_id, task_id, node_id, version, direction, delegated_by, planner_agent, "
            "operations, minutes, token_budget, status, created_at) "
            "VALUES (9, 'task-alpha', 'node_leaf', 1, 'try induction', 'Alice', 'planner-1', '[\"verify\"]', 15, 50000, 'OPEN', 1700000030.0)"
        )
        conn.execute(
            "INSERT INTO exploration_events(event_id, work_id, operator, agent, epoch, kind, content, source_event, created_at) "
            "VALUES (20, 9, 'Alice', 'agent-1', 1, 'note', 'grandchild event', 10, 1700000032.0), "
            "(10, 9, 'Alice', 'agent-1', 1, 'note', 'child event', 5, 1700000031.0), "
            "(5, 9, 'Alice', 'agent-1', 1, 'claimed', 'root event', NULL, 1700000030.5)"
        )

        # Table with NO PRIMARY KEY and duplicate rows.
        conn.execute(
            "INSERT INTO proposal_attempts(member_key, created_at) VALUES "
            "('bob', 1700000040.0), ('Alice', 1700000040.0), ('bob', 1700000040.0)"
        )

        # NUMERIC columns (large token counts).
        conn.execute(
            "INSERT INTO contribution_sessions(session_id, task_id, node_id, agent_id, member_key, "
            "started_at, last_activity_at, reported_input_tokens, reported_output_tokens, reported_total_tokens) "
            "VALUES (15, 'task-alpha', 'node_leaf', 'a1', 'Alice', 1700000050.0, 1700000060.0, 100000000000, 23456789012345, 23556789012345)"
        )

        # Verifier worker + BYTEA inventory part + BYTEA certificate artifact.
        conn.execute(
            "INSERT INTO verifier_workers(worker_id, trusted, member_id, backend, last_heartbeat_at) "
            "VALUES ('w-1', 1, 'Alice', 'mock', 1700000070.0)"
        )
        conn.execute(
            "INSERT INTO verifier_inventory_parts(worker_id, batch_id, part, total, backend, trusted, inventory, expires_at) "
            "VALUES ('w-1', 'b-1', 0, 1, 'mock', 1, ?, 1700009999.0)",
            (b"\x00\x01\x02inventory\xff\xfe",),
        )
        conn.execute(
            "INSERT INTO certificate_jobs(task_id, merge_version, source_sha256, baseline_id, baseline_json, "
            "status, created_at, artifact, artifact_sha256) "
            "VALUES ('Task_Beta', 2, 'abc123', 'base-1', '{}', 'READY', 1700000080.0, ?, 'def456')",
            (b"\x89KPROOF\x00\r\n\x1a\n\xff",),
        )

        # Legacy verifier_admissions with old shared/advanced tiers and dropped image column.
        conn.execute(
            "INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, image, expires_at) "
            "VALUES ('adm-1', 'Alice', 'w-1', 'shared', 'base-1', 'reg/img:v1', 1700009999.0), "
            "('adm-2', 'Alice', 'w-1', 'advanced', 'base-1', 'reg/img:v2', 1700009999.0)"
        )

        # Global notices + receipts.
        conn.execute(
            "INSERT INTO global_notices(id, publisher, request_key, audience, body, level, public, action, task_id, created_at, starts_at) "
            "VALUES (7, 'lead', 'rk-1', 'agent', 'Heads up', 'info', 0, 'inform', NULL, 1700000090.0, 1700000090.0)"
        )
        conn.execute(
            "INSERT INTO global_receipts(notice_id, member, delivered_at, acknowledged_at) "
            "VALUES (7, 'Alice', 1700000091.0, NULL)"
        )

        # Extra SQLite-only table not in PG schema.
        conn.execute("INSERT INTO legacy_scratch(k, v) VALUES ('old', 'ignored')")

        conn.commit()
    finally:
        conn.close()
    return path


# ---------------------------------------------------------------------------
# Faithful in-memory Fake PostgreSQL Server & Connection Harness
# ---------------------------------------------------------------------------


class FakePGIntegrityError(psycopg.IntegrityError):
    """Raised by the in-memory PG harness on PK or FK violation."""


class FakePGReadOnlyError(psycopg.ProgrammingError):
    """Raised when any write statement runs in a read-only transaction."""


class FakePGServer:
    """In-memory PostgreSQL emulator enforcing PKs, FKs, types, triggers, sequences & TX atomicity."""

    def __init__(
        self,
        *,
        ddl_sql: str | None = None,
        schema_name: str = "public",
        bootstrapped: bool = False,
    ):
        self.ddl_sql = ddl_sql
        self.default_schema = schema_name
        self.schemas: set[str] = {"public"}
        if bootstrapped or schema_name != "public":
            self.schemas.add(schema_name)
        self.schema_info: dict[str, mig.PgSchemaInfo] = {}
        self.data: dict[str, dict[str, list[dict[str, Any]]]] = {}
        self.sequences: dict[tuple[str, str], list[Any]] = {}  # (schema, seq_name) -> [last_value, is_called]
        self.user_triggers_enabled: dict[tuple[str, str], bool] = {}
        self.ddl_applied: set[str] = set()
        if bootstrapped:
            self.bootstrap_schema(schema_name)

    def bootstrap_schema(self, schema_name: str) -> None:
        self.schemas.add(schema_name)
        parsed = mig.parse_canonical_pg_ddl(self.ddl_sql, schema_name=schema_name)
        self.schema_info[schema_name] = parsed
        self.data.setdefault(schema_name, {})
        for tname, tspec in parsed.tables.items():
            self.data[schema_name].setdefault(tname, [])
            self.user_triggers_enabled.setdefault((schema_name, tname), True)
            for seq in tspec.sequences:
                self.sequences.setdefault((schema_name, seq.seq_name), [1, False])
        self.ddl_applied.add(schema_name)

    def snapshot_state(self) -> tuple[Any, ...]:
        return (
            copy.deepcopy(self.schemas),
            copy.deepcopy(self.schema_info),
            copy.deepcopy(self.data),
            copy.deepcopy(self.user_triggers_enabled),
            copy.deepcopy(self.ddl_applied),
        )

    def restore_state(self, snap: tuple[Any, ...]) -> None:
        (
            self.schemas,
            self.schema_info,
            self.data,
            self.user_triggers_enabled,
            self.ddl_applied,
        ) = snap

    def connect(self, _dsn: str) -> FakePGConnection:
        return FakePGConnection(self)


def _pg_cast_store(value: Any, col: mig.ColumnSpec) -> Any:
    if value is None:
        return None
    kind = col.canonical_kind
    if kind == "boolean":
        if not isinstance(value, bool):
            raise FakePGIntegrityError(f"BOOLEAN column {col.name} expects bool, got {type(value).__name__}")
        return value
    if kind in ("jsonb", "json"):
        if isinstance(value, str):
            parsed = json.loads(value)
        else:
            parsed = value
        # PostgreSQL jsonb normalizes key ordering & whitespace.
        return json.dumps(parsed, sort_keys=True, ensure_ascii=False, separators=(", ", ": "))
    if kind == "bytea":
        if isinstance(value, memoryview):
            return value.tobytes()
        if isinstance(value, (bytes, bytearray)):
            return bytes(value)
        raise FakePGIntegrityError(f"BYTEA column {col.name} expects bytes")
    if kind == "int":
        if isinstance(value, bool) or not isinstance(value, int):
            raise FakePGIntegrityError(f"integer column {col.name} expects int, got {value!r}")
        return int(value)
    if kind == "numeric":
        if isinstance(value, Decimal):
            return value
        return Decimal(str(value))
    if kind in ("real", "float"):
        return float(value)
    return str(value)


def _sort_key_for_value(val: Any, col: mig.ColumnSpec) -> tuple[int, Any]:
    if val is None:
        return (0, "")
    if col.is_text_collatable:
        return (1, str(val).encode("utf-8"))
    if col.canonical_kind == "bytea":
        return (1, bytes(val))
    if col.canonical_kind == "boolean":
        return (1, int(bool(val)))
    if col.canonical_kind == "numeric":
        return (1, Decimal(val))
    return (1, val)


class FakePGCursor:
    def __init__(self, conn: FakePGConnection):
        self._conn = conn
        self._rows: list[tuple[Any, ...]] = []
        self._pos = 0
        self.rowcount = 0

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        return False

    def execute(self, sql: str, params=None):
        self._rows, self.rowcount = self._conn._exec(sql, params)
        self._pos = 0
        return self

    def executemany(self, sql: str, seq_of_params):
        total = 0
        for params in seq_of_params:
            _rows, rc = self._conn._exec(sql, params)
            total += rc
        self._rows = []
        self._pos = 0
        self.rowcount = total
        return self

    def fetchone(self):
        if self._pos >= len(self._rows):
            return None
        row = self._rows[self._pos]
        self._pos += 1
        return row

    def fetchall(self):
        rest = self._rows[self._pos :]
        self._pos = len(self._rows)
        return list(rest)

    def fetchmany(self, size: int = 500):
        chunk = self._rows[self._pos : self._pos + size]
        self._pos += len(chunk)
        return list(chunk)

    def __iter__(self):
        while self._pos < len(self._rows):
            row = self._rows[self._pos]
            self._pos += 1
            yield row


class FakePGConnection:
    """In-memory connection implementing both raw psycopg and PGConnection interfaces."""

    def __init__(self, server: FakePGServer):
        self.server = server
        self.current_schema = server.default_schema
        self.read_only = False
        self._in_tx = False
        self._tx_snapshot: tuple[Any, ...] | None = None
        self.closed = False
        self.executed_sql: list[str] = []

    def cursor(self) -> FakePGCursor:
        return FakePGCursor(self)

    def _begin_if_needed(self) -> None:
        if not self._in_tx:
            self._tx_snapshot = self.server.snapshot_state()
            self._in_tx = True

    def commit(self) -> None:
        self._in_tx = False
        self._tx_snapshot = None
        self.read_only = False

    def rollback(self) -> None:
        if self._in_tx and self._tx_snapshot is not None:
            self.server.restore_state(self._tx_snapshot)
        self._in_tx = False
        self._tx_snapshot = None
        self.read_only = False

    def close(self) -> None:
        if self._in_tx:
            self.rollback()
        self.closed = True

    # PGConnection-compatible methods for migrations.apply_pending & goldbach_policy.
    def execute(self, sql: str, params=None) -> FakePGCursor:
        cur = FakePGCursor(self)
        cur.execute(sql, params)
        return cur

    def executescript(self, sql: str) -> None:
        self._begin_if_needed()
        if self.read_only:
            raise FakePGReadOnlyError("cannot execute DDL in read-only transaction")
        self.executed_sql.append(sql[:80])
        if "CREATE TABLE IF NOT EXISTS" in sql and "tasks" in sql:
            self.server.bootstrap_schema(self.current_schema)
        elif (
            "CREATE TABLE IF NOT EXISTS schema_migrations" in sql
            or "CREATE TABLE IF NOT EXISTS runtime_settings" in sql
        ):
            if self.current_schema not in self.server.schema_info:
                self.server.bootstrap_schema(self.current_schema)
        elif "CREATE OR REPLACE TRIGGER" in sql:
            for key in list(self.server.user_triggers_enabled):
                if key[0] == self.current_schema:
                    self.server.user_triggers_enabled[key] = True

    def _next_seq(self, schema: str, seq_name: str) -> int:
        state = self.server.sequences.setdefault((schema, seq_name), [1, False])
        if not state[1]:
            state[1] = True
            return int(state[0])
        state[0] = int(state[0]) + 1
        return int(state[0])

    def _insert_row(self, table: str, cols: list[str], vals: Sequence[Any], *, on_conflict_nothing: bool = False) -> int:
        schema = self.current_schema
        tspec = self.server.schema_info[schema].tables[table]
        rows = self.server.data[schema][table]

        row_dict: dict[str, Any] = {}
        for cname, cspec in tspec.columns.items():
            if cname in cols:
                raw_val = vals[cols.index(cname)]
                row_dict[cname] = _pg_cast_store(raw_val, cspec)
            else:
                seq_match = next((s for s in tspec.sequences if s.column == cname), None)
                if seq_match is not None:
                    row_dict[cname] = self._next_seq(schema, seq_match.seq_name)
                elif cspec.is_required:
                    raise FakePGIntegrityError(f"NOT NULL violation on {table}.{cname}")
                else:
                    row_dict[cname] = None

        # Enforce PRIMARY KEY uniqueness.
        if tspec.primary_key:
            new_pk = tuple(row_dict[c] for c in tspec.primary_key)
            for existing in rows:
                if tuple(existing[c] for c in tspec.primary_key) == new_pk:
                    if on_conflict_nothing:
                        return 0
                    raise FakePGIntegrityError(f"duplicate PK on {table}: {new_pk!r}")

        # Enforce UNIQUE constraints.
        for uk in tspec.unique_keys:
            new_uk = tuple(row_dict[c] for c in uk)
            if any(v is None for v in new_uk):
                continue
            for existing in rows:
                if tuple(existing[c] for c in uk) == new_uk:
                    if on_conflict_nothing:
                        return 0
                    raise FakePGIntegrityError(f"duplicate UNIQUE on {table}{uk}: {new_uk!r}")

        # Append before self-FK check (matching PostgreSQL's row-after-insert FK check).
        rows.append(row_dict)

        # Enforce Foreign Keys (both inter-table and self-referential!).
        for fk in tspec.foreign_keys:
            fk_vals = tuple(row_dict[c] for c in fk.columns)
            if any(v is None for v in fk_vals):
                continue
            ref_rows = self.server.data[schema][fk.ref_table]
            if not any(tuple(r[rc] for rc in fk.ref_columns) == fk_vals for r in ref_rows):
                rows.pop()
                raise FakePGIntegrityError(
                    f"FK violation on {table}{fk.columns}={fk_vals!r} -> {fk.ref_table}{fk.ref_columns}"
                )

        # Simulate ProofMesh's summary_on_insert user trigger on nodes!
        if (
            table == "nodes"
            and self.server.user_triggers_enabled.get((schema, "nodes"), False)
            and "node_summary_changes" in self.server.schema_info[schema].tables
        ):
            self._insert_row(
                "node_summary_changes",
                ["node_id", "task_id"],
                [row_dict["node_id"], row_dict["task_id"]],
            )

        return 1

    def _exec(self, sql: str, params=None) -> tuple[list[tuple[Any, ...]], int]:
        self._begin_if_needed()
        self.executed_sql.append(sql)
        s = " ".join(sql.strip().split())
        s_upper = s.upper()

        if s_upper == "SET TRANSACTION READ ONLY":
            self.read_only = True
            return [], 0

        if s_upper.startswith("SET LOCAL SEARCH_PATH TO "):
            m = re.search(r'SET LOCAL SEARCH_PATH TO "?(\w+)"?', s, re.IGNORECASE)
            if m:
                self.current_schema = m.group(1)
            return [], 0

        if s_upper.startswith("CREATE SCHEMA IF NOT EXISTS "):
            if self.read_only:
                raise FakePGReadOnlyError("CREATE SCHEMA in read-only tx")
            m = re.search(r'CREATE SCHEMA IF NOT EXISTS "?(\w+)"?', s, re.IGNORECASE)
            if m:
                self.server.schemas.add(m.group(1))
            return [], 0

        if s_upper.startswith("SELECT PG_ADVISORY_XACT_LOCK") or s_upper == "SET CONSTRAINTS ALL DEFERRED":
            return [(None,)], 0

        if s_upper == "SELECT CURRENT_SCHEMA()":
            return [(self.current_schema,)], 1

        if "FROM INFORMATION_SCHEMA.SCHEMATA" in s_upper:
            target = params[0]
            return ([(1,)], 1) if target in self.server.schemas else ([], 0)

        if "FROM PG_CLASS C JOIN PG_NAMESPACE N" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            return [(t,) for t in sorted(info.tables)], len(info.tables)

        if "FROM INFORMATION_SCHEMA.COLUMNS" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            out = []
            for tname in sorted(info.tables):
                for c in info.tables[tname].columns.values():
                    out.append(
                        (
                            tname,
                            c.name,
                            c.data_type,
                            c.udt_name,
                            "YES" if c.nullable else "NO",
                            "default" if c.has_default else None,
                            "YES" if c.is_identity else "NO",
                            "ALWAYS" if c.identity_always else ("BY DEFAULT" if c.is_identity else None),
                            c.ordinal_position,
                        )
                    )
            return out, len(out)

        if "FROM PG_CONSTRAINT CON" in s_upper and "CON.CONTYPE = 'P'" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            out = []
            for tname in sorted(info.tables):
                for idx, col in enumerate(info.tables[tname].primary_key, 1):
                    out.append((tname, col, idx))
            return out, len(out)

        if "FROM PG_CONSTRAINT CON" in s_upper and "CON.CONTYPE = 'U'" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            out = []
            for tname in sorted(info.tables):
                for u_i, uk in enumerate(info.tables[tname].unique_keys, 1):
                    for idx, col in enumerate(uk, 1):
                        out.append((tname, f"{tname}_uq_{u_i}", col, idx))
            return out, len(out)

        if "FROM PG_CONSTRAINT CON" in s_upper and "CON.CONTYPE = 'F'" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            out = []
            for tname in sorted(info.tables):
                for fk in info.tables[tname].foreign_keys:
                    for idx, (sc, rc) in enumerate(zip(fk.columns, fk.ref_columns, strict=True), 1):
                        out.append((tname, fk.constraint_name, fk.ref_table, sc, rc, idx, fk.deferrable))
            return out, len(out)

        if "FROM PG_CLASS SEQ" in s_upper and "PG_DEPEND" in s_upper:
            info = self.server.schema_info.get(self.current_schema)
            if info is None:
                return [], 0
            out = []
            for tname in sorted(info.tables):
                for seq in info.tables[tname].sequences:
                    out.append((tname, seq.column, seq.seq_schema, seq.seq_name))
            return out, len(out)

        m_trg = re.match(r'ALTER TABLE "([^"]+)" (DISABLE|ENABLE) TRIGGER USER$', s, re.IGNORECASE)
        if m_trg:
            if self.read_only:
                raise FakePGReadOnlyError("ALTER TABLE in read-only tx")
            tname, action = m_trg.group(1), m_trg.group(2).upper()
            self.server.user_triggers_enabled[(self.current_schema, tname)] = (action == "ENABLE")
            return [], 0

        if s_upper.startswith("TRUNCATE TABLE "):
            if self.read_only:
                raise FakePGReadOnlyError("TRUNCATE in read-only tx")
            m_tr = re.match(r"TRUNCATE TABLE (.+?) RESTART IDENTITY", s, re.IGNORECASE)
            assert m_tr is not None
            tables = [t.strip().strip('"') for t in m_tr.group(1).split(",")]
            for t in tables:
                self.server.data[self.current_schema][t] = []
                for seq in self.server.schema_info[self.current_schema].tables[t].sequences:
                    self.server.sequences[(self.current_schema, seq.seq_name)] = [1, False]
            return [], 0

        m_setval = re.match(r"SELECT SETVAL\(", s_upper)
        if m_setval:
            if self.read_only:
                raise FakePGReadOnlyError("setval in read-only tx")
            qual, val, is_called = params
            parts = [p.strip().strip('"') for p in str(qual).split(".")]
            seq_schema, seq_name = parts[0], parts[1]
            self.server.sequences[(seq_schema, seq_name)] = [int(val), bool(is_called)]
            return [(int(val),)], 1

        m_seq_read = re.match(
            r'SELECT last_value, is_called FROM "([^"]+)"\."([^"]+)"$', s, re.IGNORECASE
        )
        if m_seq_read:
            seq_schema, seq_name = m_seq_read.group(1), m_seq_read.group(2)
            state = self.server.sequences.get((seq_schema, seq_name), [1, False])
            return [(state[0], state[1])], 1

        m_cnt = re.match(r'SELECT COUNT\(\*\) FROM "([^"]+)"$', s, re.IGNORECASE)
        if m_cnt:
            tname = m_cnt.group(1)
            return [(len(self.server.data[self.current_schema][tname]),)], 1

        m_max = re.match(r'SELECT MAX\("([^"]+)"\) FROM "([^"]+)"$', s, re.IGNORECASE)
        if m_max:
            cname, tname = m_max.group(1), m_max.group(2)
            vals = [r[cname] for r in self.server.data[self.current_schema][tname] if r[cname] is not None]
            return [(max(vals) if vals else None,)], 1

        m_ins = re.match(
            r'INSERT INTO "?([^"( ]+)"?\s*\(([^)]+)\)(?:\s+OVERRIDING SYSTEM VALUE)?\s+VALUES\s*\(([^)]+)\)(.*)$',
            s,
            re.IGNORECASE,
        )
        if m_ins:
            if self.read_only:
                raise FakePGReadOnlyError("INSERT in read-only tx")
            tname = m_ins.group(1)
            cols = [c.strip().strip('"') for c in m_ins.group(2).split(",")]
            raw_vals_spec = [v.strip() for v in m_ins.group(3).split(",")]
            tail = m_ins.group(4).upper()
            p_iter = iter(params or ())
            resolved_vals = []
            for spec in raw_vals_spec:
                if spec in ("%s", "?"):
                    resolved_vals.append(next(p_iter))
                elif spec.isdigit():
                    resolved_vals.append(int(spec))
                else:
                    resolved_vals.append(spec.strip("'"))
            rc = self._insert_row(
                tname, cols, resolved_vals, on_conflict_nothing="ON CONFLICT" in tail
            )
            return [], rc

        m_upd = re.match(
            r'UPDATE "?([^" ]+)"? SET (.+?) WHERE (.+)$', s, re.IGNORECASE
        )
        if m_upd:
            if self.read_only:
                raise FakePGReadOnlyError("UPDATE in read-only tx")
            tname = m_upd.group(1)
            set_clauses = [p.strip() for p in m_upd.group(2).split(",")]
            where_clauses = [p.strip() for p in re.split(r"\s+AND\s+", m_upd.group(3), flags=re.IGNORECASE)]
            tspec = self.server.schema_info[self.current_schema].tables[tname]
            set_cols = [c.split("=", 1)[0].strip().strip('"') for c in set_clauses]
            p_iter = iter(params or ())
            set_vals = [next(p_iter) for _ in set_cols]
            where_preds = []
            for wc in where_clauses:
                lhs, rhs = [x.strip() for x in wc.split("=", 1)]
                lhs_col = lhs.strip('"')
                if rhs in ("%s", "?"):
                    where_preds.append((lhs_col, next(p_iter)))
                else:
                    where_preds.append((lhs_col, rhs.strip("'")))
            updated = 0
            rows = self.server.data[self.current_schema][tname]
            for row in rows:
                if all(row.get(k) == v for k, v in where_preds):
                    for sc, sv in zip(set_cols, set_vals, strict=True):
                        row[sc] = _pg_cast_store(sv, tspec.columns[sc])
                    # Re-check FKs on updated row.
                    for fk in tspec.foreign_keys:
                        fk_vals = tuple(row[c] for c in fk.columns)
                        if any(v is None for v in fk_vals):
                            continue
                        ref_rows = self.server.data[self.current_schema][fk.ref_table]
                        if not any(tuple(r[rc] for rc in fk.ref_columns) == fk_vals for r in ref_rows):
                            raise FakePGIntegrityError(f"FK violation on UPDATE {tname}{fk.columns}")
                    updated += 1
            return [], updated

        # Generic SELECT handler (supports WHERE, ORDER BY, ::text casts, NOT IN, IN).
        m_sel = re.match(
            r'SELECT (.+?) FROM "?([^" ]+)"?(?:\s+WHERE\s+(.+?))?(?:\s+ORDER BY\s+(.+))?$',
            s,
            re.IGNORECASE,
        )
        if m_sel:
            proj_raw = [p.strip() for p in m_sel.group(1).split(",")]
            tname = m_sel.group(2)
            where_str = m_sel.group(3)
            order_str = m_sel.group(4)

            tspec = self.server.schema_info[self.current_schema].tables[tname]
            rows = list(self.server.data[self.current_schema][tname])

            if where_str:
                m_notin = re.match(r'"?(\w+)"?\s+NOT IN\s*\(([^)]+)\)', where_str, re.IGNORECASE)
                m_in = re.match(r'"?(\w+)"?\s+IN\s*\(([^)]+)\)', where_str, re.IGNORECASE)
                m_eq = re.match(r'"?(\w+)"?\s*=\s*(%s|\?)', where_str, re.IGNORECASE)
                if m_notin:
                    col = m_notin.group(1)
                    excluded = set(params or ())
                    rows = [r for r in rows if r[col] not in excluded]
                elif m_in:
                    col = m_in.group(1)
                    items = [x.strip().strip("'") for x in m_in.group(2).split(",")]
                    rows = [r for r in rows if r[col] in items]
                elif m_eq:
                    col = m_eq.group(1)
                    val = params[0]
                    rows = [r for r in rows if r[col] == val]

            if order_str:
                order_cols = []
                for part in order_str.split(","):
                    m_oc = re.match(r'"?(\w+)"?', part.strip())
                    if m_oc:
                        order_cols.append(m_oc.group(1))
                rows.sort(
                    key=lambda r: tuple(
                        _sort_key_for_value(r[c], tspec.columns[c]) for c in order_cols
                    )
                )

            out_rows: list[tuple[Any, ...]] = []
            for r in rows:
                tup = []
                for p in proj_raw:
                    cast_text = p.lower().endswith("::text")
                    col = p[:-6] if cast_text else p
                    col = col.strip().strip('"')
                    val = r[col]
                    if cast_text and val is not None:
                        val = str(val)
                    tup.append(val)
                out_rows.append(tuple(tup))
            return out_rows, len(out_rows)

        raise NotImplementedError(f"FakePGConnection unhandled SQL: {sql}")


# ---------------------------------------------------------------------------
# Unit Tests (100% offline, zero PostgreSQL server required)
# ---------------------------------------------------------------------------


def test_redact_dsn_masks_passwords_and_query_params():
    assert mig.redact_dsn(None) is None
    assert mig.redact_dsn("") == ""
    assert (
        mig.redact_dsn("postgresql://proofmesh:superSecret123@127.0.0.1:5432/proofmesh")
        == "postgresql://proofmesh:***@127.0.0.1:5432/proofmesh"
    )
    assert (
        mig.redact_dsn("postgres://user:p%40ss:word@[::1]:5432/db?sslmode=require&password=qpass")
        == "postgres://user:***@[::1]:5432/db?sslmode=require&password=%2A%2A%2A"
    )
    assert (
        mig.redact_dsn("postgresql://user@localhost/proofmesh")
        == "postgresql://user@localhost/proofmesh"
    )
    assert (
        mig.redact_dsn("host=localhost user=pm password='my secret' dbname=pm")
        == "host=localhost user=pm password=*** dbname=pm"
    )

    with pytest.raises(mig.MigrationError) as exc_info:
        mig.resolve_dsn_safely("mysql://admin:topsecret@db.internal/app")
    assert "topsecret" not in str(exc_info.value)
    assert "***" in str(exc_info.value)


def test_topological_sort_tables_proofmesh_and_cycles():
    canonical = mig.parse_canonical_pg_ddl()
    assert len(canonical.tables) >= 50
    order, cycles = mig.topological_sort_tables(canonical.tables.keys(), canonical)
    assert cycles == []
    assert len(order) == len(canonical.tables)
    pos = {t: i for i, t in enumerate(order)}
    for tname, tspec in canonical.tables.items():
        for fk in tspec.foreign_keys:
            if fk.ref_table != tname:
                assert pos[fk.ref_table] < pos[tname], f"{fk.ref_table} must precede {tname}"

    # Synthetic graph with multi-table cycle (a -> b -> c -> a), self-FK (e -> e),
    # and acyclic root (d -> a).
    cycle_schema = mig.PgSchemaInfo(
        schema_name="public",
        tables={
            "a": mig.TableSpec(
                "a",
                {"id": mig.ColumnSpec("id", "integer")},
                ("id",),
                foreign_keys=(mig.ForeignKeySpec("fk1", "a", "b", ("id",), ("id",)),),
            ),
            "b": mig.TableSpec(
                "b",
                {"id": mig.ColumnSpec("id", "integer")},
                ("id",),
                foreign_keys=(mig.ForeignKeySpec("fk2", "b", "c", ("id",), ("id",)),),
            ),
            "c": mig.TableSpec(
                "c",
                {"id": mig.ColumnSpec("id", "integer")},
                ("id",),
                foreign_keys=(mig.ForeignKeySpec("fk3", "c", "a", ("id",), ("id",)),),
            ),
            "d": mig.TableSpec(
                "d",
                {"id": mig.ColumnSpec("id", "integer")},
                ("id",),
            ),
            "e": mig.TableSpec(
                "e",
                {"id": mig.ColumnSpec("id", "integer")},
                ("id",),
                foreign_keys=(mig.ForeignKeySpec("fk_self", "e", "e", ("id",), ("id",)),),
            ),
        },
    )
    cyc_order, cyc_nodes = mig.topological_sort_tables(cycle_schema.tables, cycle_schema)
    assert cyc_nodes == ["a", "b", "c"]
    assert cyc_order[:2] == ["d", "e"]
    assert cyc_order[2:] == ["a", "b", "c"]


def test_order_self_referential_keys_tree_self_loop_and_cycle():
    rows = [
        ("leaf", (("mid",),), (("leaf",),)),
        ("mid", (("root",),), (("mid",),)),
        ("root", ((None,),), (("root",),)),
        ("self_loop", (("self_loop",),), (("self_loop",),)),
        ("cyc_a", (("cyc_b",),), (("cyc_a",),)),
        ("cyc_b", (("cyc_a",),), (("cyc_b",),)),
    ]
    ordered, cycle_keys = mig.order_self_referential_keys(rows)
    assert ordered.index("root") < ordered.index("mid") < ordered.index("leaf")
    assert "self_loop" not in cycle_keys
    assert cycle_keys == ["cyc_a", "cyc_b"]


def test_type_normalization_and_canonical_checksum_equivalence():
    bool_col = mig.ColumnSpec("flag", "boolean", "bool")
    assert mig.normalize_value_for_pg(0, bool_col, table="t") is False
    assert mig.normalize_value_for_pg(1, bool_col, table="t") is True
    assert mig.normalize_value_for_pg(None, bool_col, table="t") is None
    with pytest.raises(mig.MigrationError):
        mig.normalize_value_for_pg(2, bool_col, table="t")
    assert mig.canonicalize_cell(1, bool_col, table="t", source="sqlite") == mig.canonicalize_cell(
        True, bool_col, table="t", source="pg"
    )

    jsonb_col = mig.ColumnSpec("meta", "jsonb", "jsonb")
    sq_json = '{"b": 1, "a": [2, {"y": -0.0, "x": true}]}'
    pg_json = '{"a": [2, {"x": true, "y": 0.0}], "b": 1}'
    assert mig.canonicalize_cell(sq_json, jsonb_col, table="t", source="sqlite") == (
        mig.canonicalize_cell(pg_json, jsonb_col, table="t", source="pg")
    )
    # JSON string scalar vs SQL NULL vs JSON null must all stay distinct & match across sides.
    assert mig.canonicalize_cell('"hello"', jsonb_col, table="t", source="sqlite") == (
        mig.canonicalize_cell('"hello"', jsonb_col, table="t", source="pg")
    )
    assert mig.canonicalize_cell("null", jsonb_col, table="t", source="sqlite") == (
        mig.canonicalize_cell("null", jsonb_col, table="t", source="pg")
    )
    assert mig.canonicalize_cell("null", jsonb_col, table="t", source="sqlite") != (
        mig.canonicalize_cell(None, jsonb_col, table="t", source="pg")
    )
    with pytest.raises(mig.MigrationError, match="invalid JSON"):
        mig.normalize_value_for_pg("{not-json", jsonb_col, table="t")

    num_col = mig.ColumnSpec("tokens", "numeric", "numeric")
    assert mig.canonicalize_cell(123456, num_col, table="t", source="sqlite") == (
        mig.canonicalize_cell(Decimal("123456.00"), num_col, table="t", source="pg")
    )

    bytea_col = mig.ColumnSpec("blob", "bytea", "bytea")
    assert mig.canonicalize_cell(b"\x00abc\xff", bytea_col, table="t", source="sqlite") == (
        mig.canonicalize_cell(memoryview(b"\x00abc\xff"), bytea_col, table="t", source="pg")
    )

    text_col = mig.ColumnSpec("body", "text", "text")
    with pytest.raises(mig.MigrationError, match="NUL byte"):
        mig.normalize_value_for_pg("bad\x00text", text_col, table="t")


def test_sqlite_preflight_missing_and_corrupt_file(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_DATABASE_URL", raising=False)
    monkeypatch.delenv("DATABASE_URL", raising=False)
    monkeypatch.delenv("PROOFMESH_DB_SCHEMA", raising=False)
    missing = tmp_path / "does_not_exist.sqlite3"
    code, report = mig.run_migration(sqlite_path=missing, dry_run=True)
    assert code == 1
    assert any("does not exist" in e for e in report["errors"])

    corrupt = tmp_path / "corrupt.sqlite3"
    corrupt.write_bytes(b"not a valid sqlite database header at all" * 64)
    code, report = mig.run_migration(sqlite_path=corrupt, dry_run=True)
    assert code == 1
    assert report["status"] == "error"
    assert report["errors"]


def test_dry_run_offline_and_with_non_empty_pg_never_mutates(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_DATABASE_URL", raising=False)
    monkeypatch.delenv("DATABASE_URL", raising=False)
    monkeypatch.delenv("PROOFMESH_DB_SCHEMA", raising=False)
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    mtime_before = sq_path.stat().st_mtime_ns

    # 1. Offline dry-run without DSN compares against canonical PG DDL.
    code, report = mig.run_migration(sqlite_path=sq_path, dry_run=True)
    assert code == 0, report["errors"]
    assert report["sqlite_integrity"] == "ok"
    assert report["database_url"] is None
    assert "runtime_settings" in report["schema_diff"]["missing_in_sqlite"]
    assert "verifier_admission_challenges" in report["schema_diff"]["missing_in_sqlite"]
    assert "legacy_scratch" in report["schema_diff"]["extra_in_sqlite"]
    assert "seq" in report["schema_diff"]["column_diffs"]["nodes"]["pg_only_defaulted"]
    assert "image" in report["schema_diff"]["column_diffs"]["verifier_admissions"]["sqlite_only"]
    assert report["sqlite_row_counts"]["nodes"] == 4
    assert sq_path.stat().st_mtime_ns == mtime_before

    # 2. Dry-run against non-empty Fake PG stays strictly read-only and warns.
    server = FakePGServer(bootstrapped=True)
    server.data["public"]["tasks"].append({"task_id": "preexisting"})
    code, report = mig.run_migration(
        sqlite_path=sq_path,
        database_url="postgresql://pm:secret@localhost:5432/pm",
        dry_run=True,
        pg_connect=server.connect,
    )
    assert code == 0, report["errors"]
    assert report["database_url"] == "postgresql://pm:***@localhost:5432/pm"
    assert report["pg_non_empty_tables"] == {"tasks": 1}
    assert any("--truncate" in w for w in report.get("warnings", []))
    assert len(server.data["public"]["tasks"]) == 1


def test_full_migration_and_verify_only_on_fake_pg(tmp_path):
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    server = FakePGServer(bootstrapped=False)

    code, report = mig.run_migration(
        sqlite_path=sq_path,
        database_url="postgresql://pm:secret_pw@127.0.0.1:5432/proofmesh",
        batch_size=2,
        pg_connect=server.connect,
    )
    assert code == 0, report
    assert report["status"] == "ok"
    assert report["database_url"] == "postgresql://pm:***@127.0.0.1:5432/proofmesh"
    assert report["legacy_remaps"] == {"verifier_admissions.tier": 2}
    assert report["verification"]["ok"] is True
    assert report["verification"]["schema_migrations"]["ok"] is True
    assert report["verification"]["schema_migrations"]["recorded_versions"] == [
        migrations.BASELINE_VERSION,
        *(m.version for m in migrations.MIGRATIONS),
    ]

    # Verify triggers were re-enabled after migration (and didn't corrupt node_summary_changes).
    assert server.user_triggers_enabled[("public", "nodes")] is True
    assert len(server.data["public"]["node_summary_changes"]) == 3

    # Verify sequences advanced past MAX values (including gaps).
    assert server.sequences[("public", "task_notes_note_id_seq")] == [42, True]
    assert server.sequences[("public", "global_notices_id_seq")] == [7, True]
    assert server.sequences[("public", "github_audit_id_seq")] == [100, True]
    assert server.sequences[("public", "node_summary_changes_change_id_seq")] == [25, True]
    assert server.sequences[("public", "nodes_seq_seq")][0] >= 4

    # Verify legacy verifier_admissions.tier remapped cleanly.
    tiers = sorted(r["tier"] for r in server.data["public"]["verifier_admissions"])
    assert tiers == ["basic", "heavy"]

    # Verify --verify-only passes on the migrated database without mutating it.
    code_v, report_v = mig.run_migration(
        sqlite_path=sq_path,
        database_url="postgresql://pm:secret_pw@127.0.0.1:5432/proofmesh",
        verify_only=True,
        batch_size=2,
        pg_connect=server.connect,
    )
    assert code_v == 0, report_v
    assert report_v["verification"]["ok"] is True


def test_boolean_jsonb_and_self_fk_cycle_migration_on_fake_pg(tmp_path):
    custom_pg_ddl = """
    CREATE TABLE IF NOT EXISTS schema_migrations (
        version INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        applied_at DOUBLE PRECISION NOT NULL,
        checksum TEXT NOT NULL DEFAULT ''
    );
    CREATE TABLE IF NOT EXISTS rich_items (
        id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        parent_id BIGINT REFERENCES rich_items(id),
        active BOOLEAN NOT NULL,
        payload JSONB,
        raw_blob BYTEA,
        score DOUBLE PRECISION NOT NULL,
        label TEXT NOT NULL
    );
    """
    sq_path = tmp_path / "rich.sqlite3"
    conn = sqlite3.connect(sq_path)
    try:
        conn.execute(
            "CREATE TABLE rich_items ("
            "id INTEGER PRIMARY KEY, parent_id INTEGER, active INTEGER NOT NULL, "
            "payload TEXT, raw_blob BLOB, score REAL NOT NULL, label TEXT NOT NULL)"
        )
        # Include: child before parent, nullable 2-node cycle (10 <-> 11),
        # booleans 0/1, JSON object/array/string/null/SQL NULL, -0.0, bytes, UTF-8.
        rows = [
            (2, 1, 1, '{"z": 1, "a": [true, -0.0]}', b"\x00\x01", -0.0, "child"),
            (1, None, 0, '"json-string-scalar"', None, 3.141592653589793, "root α"),
            (10, 11, 1, "null", b"cycle-a", 1.5, "cyc-a"),
            (11, 10, 0, None, b"cycle-b", 2.5, "cyc-b"),
        ]
        conn.executemany(
            "INSERT INTO rich_items VALUES (?, ?, ?, ?, ?, ?, ?)", rows
        )
        conn.commit()
    finally:
        conn.close()

    server = FakePGServer(ddl_sql=custom_pg_ddl, bootstrapped=True)
    # Seed schema_migrations matching canonical MIGRATIONS so verify_schema_migrations passes.
    conn_seed = server.connect("postgresql://pm:pw@localhost/pm")
    migrations.apply_pending(conn_seed)
    conn_seed.commit()

    # Patch _bootstrap_pg_schema to keep custom DDL in this synthetic schema test.
    orig_bootstrap = mig._bootstrap_pg_schema
    try:
        mig._bootstrap_pg_schema = lambda _adapter: ()
        code, report = mig.run_migration(
            sqlite_path=sq_path,
            database_url="postgresql://pm:pw@localhost/pm",
            pg_connect=server.connect,
        )
    finally:
        mig._bootstrap_pg_schema = orig_bootstrap

    assert code == 0, report
    assert report["verification"]["ok"] is True
    pg_rows = {r["id"]: r for r in server.data["public"]["rich_items"]}
    assert pg_rows[1]["active"] is False
    assert pg_rows[2]["active"] is True
    assert pg_rows[10]["parent_id"] == 11
    assert pg_rows[11]["parent_id"] == 10
    assert pg_rows[10]["payload"] == "null"
    assert pg_rows[11]["payload"] is None
    assert server.sequences[("public", "rich_items_id_seq")] == [11, True]


def test_checksum_mismatch_sequence_drift_and_migration_drift_detection(tmp_path):
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    server = FakePGServer(bootstrapped=False)
    dsn = "postgresql://pm:pw@localhost/pm"

    code, report = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, pg_connect=server.connect
    )
    assert code == 0, report

    # 1. Corrupt a single cell -> checksum mismatch detected.
    saved_stmt = server.data["public"]["nodes"][0]["statement"]
    server.data["public"]["nodes"][0]["statement"] = saved_stmt + "!"
    code1, rep1 = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, verify_only=True, pg_connect=server.connect
    )
    assert code1 == 1
    assert rep1["verification"]["ok"] is False
    assert rep1["verification"]["tables"]["nodes"]["ok"] is False
    assert (
        rep1["verification"]["tables"]["nodes"]["sqlite_sha256"]
        != rep1["verification"]["tables"]["nodes"]["pg_sha256"]
    )
    server.data["public"]["nodes"][0]["statement"] = saved_stmt

    # 2. Delete one row -> row count mismatch detected.
    popped = server.data["public"]["proposal_attempts"].pop()
    code2, rep2 = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, verify_only=True, pg_connect=server.connect
    )
    assert code2 == 1
    assert rep2["verification"]["tables"]["proposal_attempts"]["ok"] is False
    assert rep2["verification"]["tables"]["proposal_attempts"]["pg_count"] == 2
    assert rep2["verification"]["tables"]["proposal_attempts"]["sqlite_count"] == 3
    server.data["public"]["proposal_attempts"].append(popped)

    # 3. Rewind sequence below MAX -> sequence check fails.
    server.sequences[("public", "task_notes_note_id_seq")] = [10, True]
    code3, rep3 = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, verify_only=True, pg_connect=server.connect
    )
    assert code3 == 1
    assert rep3["verification"]["sequences"]["task_notes.note_id"]["ok"] is False
    server.sequences[("public", "task_notes_note_id_seq")] = [42, True]

    # 4. Corrupt schema_migrations checksum -> schema_migrations check fails.
    for row in server.data["public"]["schema_migrations"]:
        if row["version"] == 1:
            row["checksum"] = "0" * 64
    code4, rep4 = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, verify_only=True, pg_connect=server.connect
    )
    assert code4 == 1
    assert rep4["verification"]["schema_migrations"]["ok"] is False
    assert rep4["verification"]["schema_migrations"]["checksum_mismatches"]


def test_non_empty_target_refusal_and_truncate_flag(tmp_path):
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    server = FakePGServer(bootstrapped=False)
    dsn = "postgresql://pm:pw@localhost/pm"

    code, _ = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, pg_connect=server.connect
    )
    assert code == 0

    # Refuses by default when target is non-empty.
    code_refused, rep_refused = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, pg_connect=server.connect
    )
    assert code_refused == 1
    assert any("--truncate" in e for e in rep_refused["errors"])

    # Succeeds when --truncate is explicitly provided, preserving schema_migrations.
    code_trunc, rep_trunc = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, truncate=True, pg_connect=server.connect
    )
    assert code_trunc == 0, rep_trunc
    assert rep_trunc["verification"]["ok"] is True
    assert rep_trunc["verification"]["schema_migrations"]["ok"] is True


def test_atomic_rollback_on_mid_migration_error(tmp_path):
    sq_path = build_realistic_sqlite_db(tmp_path / "bad.sqlite3")
    # Inject a NUL byte in a later table (`task_notes`, after `tasks` and `nodes` succeed).
    conn = sqlite3.connect(sq_path)
    try:
        conn.execute("UPDATE task_notes SET content = 'bad' || char(0) || 'note' WHERE note_id = 1")
        conn.commit()
    finally:
        conn.close()

    server = FakePGServer(bootstrapped=True)
    dsn = "postgresql://pm:pw@localhost/pm"
    code, report = mig.run_migration(
        sqlite_path=sq_path, database_url=dsn, pg_connect=server.connect
    )
    assert code == 1
    assert any("NUL byte" in e for e in report["errors"])
    # Atomicity: earlier tables (`tasks`, `nodes`, etc.) MUST have rolled back to empty!
    assert server.data["public"]["tasks"] == []
    assert server.data["public"]["nodes"] == []
    assert server.data["public"]["task_notes"] == []


def test_legacy_state_dir_sidecars_and_json_report_redaction(tmp_path):
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    state_dir = tmp_path / "legacy_state"
    state_dir.mkdir()
    pool_payload = {"focus_limit": 3, "ids": ["L-one", "L-two"]}
    policy_payload = {"enabled": True, "mode": "manual", "focus_limit": 2, "task_ids": ["L-one"]}
    # Mix both naming conventions: <sqlite>.goldbach-pool.json and proofmesh.state.goldbach-policy.json.
    (state_dir / "team.sqlite3.goldbach-pool.json").write_text(
        json.dumps(pool_payload), encoding="utf-8"
    )
    (state_dir / "proofmesh.state.goldbach-policy.json").write_text(
        json.dumps(policy_payload), encoding="utf-8"
    )

    server = FakePGServer(bootstrapped=False)
    secret = "s3cr3t_P@ssw0rd_99"
    dsn = f"postgresql://proofmesh:{secret}@127.0.0.1:5432/proofmesh?sslmode=disable"

    code, report = mig.run_migration(
        sqlite_path=sq_path,
        database_url=dsn,
        legacy_state_dir=state_dir,
        pg_connect=server.connect,
    )
    assert code == 0, report
    assert report["legacy_state"]["imported_keys"] == ["policy", "pool"]
    assert report["verification"]["ok"] is True
    assert report["verification"]["legacy_settings"]["pool"]["ok"] is True
    assert report["verification"]["legacy_settings"]["policy"]["ok"] is True

    rt_rows = {r["name"]: json.loads(r["value"]) for r in server.data["public"]["runtime_settings"]}
    assert rt_rows["pool"] == pool_payload
    assert rt_rows["policy"] == policy_payload

    # Verify --verify-only with --legacy-state-dir passes too.
    code_v, rep_v = mig.run_migration(
        sqlite_path=sq_path,
        database_url=dsn,
        verify_only=True,
        legacy_state_dir=state_dir,
        pg_connect=server.connect,
    )
    assert code_v == 0, rep_v

    # Write JSON report and verify secret is completely absent.
    report_path = tmp_path / "out" / "migration_report.json"
    mig._write_json_report(report_path, report)
    raw_report = report_path.read_text(encoding="utf-8")
    assert secret not in raw_report
    assert "***" in raw_report
    parsed_report = json.loads(raw_report)
    assert parsed_report["status"] == "ok"


def test_sqlite_runtime_settings_precedence_and_missing_required_column(tmp_path, monkeypatch):
    monkeypatch.delenv("PROOFMESH_DATABASE_URL", raising=False)
    monkeypatch.delenv("DATABASE_URL", raising=False)
    monkeypatch.delenv("PROOFMESH_DB_SCHEMA", raising=False)
    # 1. SQLite already has runtime_settings('pool'), sidecar has both pool & policy:
    #    SQLite's 'pool' must win, sidecar's 'policy' is imported, and verify-only passes.
    sq_path = build_realistic_sqlite_db(tmp_path / "with_rt.sqlite3")
    conn = sqlite3.connect(sq_path)
    try:
        conn.execute(
            "CREATE TABLE runtime_settings (name TEXT PRIMARY KEY, value TEXT NOT NULL, version INTEGER NOT NULL)"
        )
        sq_pool = {"focus_limit": 5, "ids": ["L-from-sqlite"]}
        conn.execute(
            "INSERT INTO runtime_settings(name, value, version) VALUES (?, ?, ?)",
            ("pool", json.dumps(sq_pool), 3),
        )
        conn.commit()
    finally:
        conn.close()

    state_dir = tmp_path / "rt_state"
    state_dir.mkdir()
    (state_dir / "with_rt.sqlite3.goldbach-pool.json").write_text(
        json.dumps({"focus_limit": 1, "ids": ["L-stale-sidecar"]}), encoding="utf-8"
    )
    (state_dir / "with_rt.sqlite3.goldbach-policy.json").write_text(
        json.dumps({"enabled": False, "mode": "auto", "focus_limit": 1, "task_ids": []}),
        encoding="utf-8",
    )

    server = FakePGServer(bootstrapped=False)
    dsn = "postgresql://pm:pw@localhost/pm"
    code, report = mig.run_migration(
        sqlite_path=sq_path,
        database_url=dsn,
        legacy_state_dir=state_dir,
        pg_connect=server.connect,
    )
    assert code == 0, report
    assert report["legacy_state"]["imported_keys"] == ["policy"]
    assert report["verification"]["ok"] is True
    rt_rows = {r["name"]: (json.loads(r["value"]), r["version"]) for r in server.data["public"]["runtime_settings"]}
    assert rt_rows["pool"] == (sq_pool, 3)
    assert rt_rows["policy"][0]["enabled"] is False

    code_v, rep_v = mig.run_migration(
        sqlite_path=sq_path,
        database_url=dsn,
        verify_only=True,
        legacy_state_dir=state_dir,
        pg_connect=server.connect,
    )
    assert code_v == 0, rep_v

    # 2. Missing required (NOT NULL without default) PG column blocks migration cleanly.
    bad_sq = tmp_path / "missing_required.sqlite3"
    conn2 = sqlite3.connect(bad_sq)
    try:
        # tasks.module_name is NOT NULL without default in PG.
        conn2.execute("CREATE TABLE tasks (task_id TEXT PRIMARY KEY)")
        conn2.execute("INSERT INTO tasks VALUES ('t-1')")
        conn2.commit()
    finally:
        conn2.close()

    code_bad, rep_bad = mig.run_migration(sqlite_path=bad_sq, dry_run=True)
    assert code_bad == 1
    assert "tasks" in rep_bad["schema_diff"]["blocking_missing_required"]
    assert "module_name" in rep_bad["schema_diff"]["blocking_missing_required"]["tasks"]


def test_cli_main_dry_run_and_json_report(tmp_path, capsys, monkeypatch):
    monkeypatch.delenv("PROOFMESH_DATABASE_URL", raising=False)
    monkeypatch.delenv("DATABASE_URL", raising=False)
    monkeypatch.delenv("PROOFMESH_DB_SCHEMA", raising=False)
    sq_path = build_realistic_sqlite_db(tmp_path / "cli.sqlite3")
    report_path = tmp_path / "dry_report.json"
    rc = mig.main(
        [
            "--sqlite",
            str(sq_path),
            "--dry-run",
            "--json-report",
            str(report_path),
        ]
    )
    assert rc == 0
    captured = capsys.readouterr()
    assert "[OK] mode=dry_run" in captured.out
    data = json.loads(report_path.read_text(encoding="utf-8"))
    assert data["status"] == "ok"
    assert data["mode"] == "dry_run"


# ---------------------------------------------------------------------------
# Full Live PostgreSQL 16 Roundtrip Integration Test (runs in CI verify jobs)
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not os.environ.get("PROOFMESH_DATABASE_URL"),
    reason="requires PostgreSQL",
)
def test_live_postgres_full_roundtrip_and_setval(tmp_path):
    """End-to-end SQLite -> live PostgreSQL 16 migration, verify-only, setval & ProofMeshDB check."""
    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    sq_path = build_realistic_sqlite_db(tmp_path / "team.sqlite3")
    state_dir = tmp_path / "state"
    state_dir.mkdir()
    pool_payload = {"focus_limit": 2, "ids": ["L-demo-1", "L-demo-2"]}
    (state_dir / "team.sqlite3.goldbach-pool.json").write_text(
        json.dumps(pool_payload), encoding="utf-8"
    )

    with temporary_schema(dsn, prefix="pm_mig") as (resolved_dsn, tmp_schema):
        # 1. Dry-run against fresh PG schema (must not create tables).
        code_dry, rep_dry = mig.run_migration(
            sqlite_path=sq_path,
            database_url=resolved_dsn,
            schema=tmp_schema,
            dry_run=True,
        )
        assert code_dry == 0, rep_dry
        assert rep_dry["pg_target_initialized"] is False

        # 2. Full atomic migration + post-migration verification.
        code, report = mig.run_migration(
            sqlite_path=sq_path,
            database_url=resolved_dsn,
            schema=tmp_schema,
            batch_size=2,
            legacy_state_dir=state_dir,
        )
        assert code == 0, report
        assert report["status"] == "ok"
        assert report["verification"]["ok"] is True
        assert report["verification"]["schema_migrations"]["ok"] is True
        assert report["legacy_remaps"] == {"verifier_admissions.tier": 2}
        assert report["legacy_state"]["imported_keys"] == ["pool"]

        # 3. Standalone --verify-only passes against live PG 16.
        code_v, rep_v = mig.run_migration(
            sqlite_path=sq_path,
            database_url=resolved_dsn,
            schema=tmp_schema,
            verify_only=True,
            legacy_state_dir=state_dir,
        )
        assert code_v == 0, rep_v
        assert rep_v["verification"]["ok"] is True

        # 4. Non-empty target refused without --truncate; succeeds with --truncate.
        code_refuse, rep_refuse = mig.run_migration(
            sqlite_path=sq_path,
            database_url=resolved_dsn,
            schema=tmp_schema,
        )
        assert code_refuse == 1
        assert any("--truncate" in e for e in rep_refuse["errors"])

        code_trunc, rep_trunc = mig.run_migration(
            sqlite_path=sq_path,
            database_url=resolved_dsn,
            schema=tmp_schema,
            truncate=True,
            legacy_state_dir=state_dir,
        )
        assert code_trunc == 0, rep_trunc
        assert rep_trunc["verification"]["ok"] is True

        # 5. ProofMeshDB opens cleanly in read-only mode & sees exact migrations + legacy settings.
        with closing(ProofMeshDB(resolved_dsn, schema=tmp_schema, read_only=True)) as db:
            with db.transaction(write=False) as conn:
                recorded = migrations.recorded_migrations(conn)
                assert recorded[migrations.BASELINE_VERSION] == (
                    migrations.BASELINE_NAME,
                    migrations.BASELINE_CHECKSUM,
                )
                for m in migrations.MIGRATIONS:
                    assert recorded[m.version] == (m.name, m.checksum())
            snap = goldbach_policy.snapshot(db)
            assert snap["registered"] is True
            assert snap["candidates"] == ["L-demo-1", "L-demo-2"]

        # 6. Prove sequence setval works on BOTH IDENTITY (`task_notes`) and BIGSERIAL (`nodes.seq`)
        #    and that USER triggers were re-enabled (`nodes` insert updates `node_summary_changes`).
        with psycopg.connect(resolved_dsn, autocommit=False) as raw:
            with raw.cursor() as cur:
                cur.execute(f'SET LOCAL search_path TO "{tmp_schema}", public')
                cur.execute(
                    "INSERT INTO task_notes(task_id, author_member, author_role, kind, authority, content, created_at) "
                    "VALUES (%s, %s, %s, %s, %s, %s, %s) RETURNING note_id",
                    ("task-alpha", "Alice", "planner", "proof_idea", "planner", "post-migration note", 1700001000.0),
                )
                new_note_id = cur.fetchone()[0]
                assert new_note_id == 43

                cur.execute(
                    "INSERT INTO nodes(node_id, task_id, parent_node_id, statement, imports) "
                    "VALUES (%s, %s, %s, %s, %s) RETURNING seq",
                    ("node-post-mig", "task-alpha", "Node-Root", "theorem post : True", "[]"),
                )
                new_seq = cur.fetchone()[0]
                assert new_seq > 4

                cur.execute(
                    "SELECT change_id FROM node_summary_changes WHERE node_id = %s",
                    ("node-post-mig",),
                )
                change_row = cur.fetchone()
                assert change_row is not None
                assert change_row[0] > 25
            raw.commit()
