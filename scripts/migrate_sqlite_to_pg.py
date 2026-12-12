#!/usr/bin/env python3
"""One-time historical SQLite -> PostgreSQL migration and full-table verification tool.

Migrates a ProofMesh SQLite blackboard (for example ``team.sqlite3``) into a
PostgreSQL database initialized via ProofMesh's canonical schema and ordered
migrations (``proofmesh.migrations.apply_pending``), resets all owned sequences,
and performs full verification before committing:

1. Exact row-count equality for every migrated table;
2. Deterministic canonical SHA-256 checksum over every migrated table ordered
   by primary key (or unique / full-row deterministic key);
3. Sequence watermark verification (every owned sequence advances past MAX);
4. ``schema_migrations`` completeness and checksum validation matching both the
   Python Host and Rust ``pm-host``.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import heapq
import json
import math
import os
import re
import sqlite3
import struct
import sys
import time
from collections.abc import Callable, Iterable, Sequence
from contextlib import suppress
from dataclasses import dataclass, field
from datetime import UTC, datetime
from decimal import Decimal, InvalidOperation
from pathlib import Path
from typing import Any
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

# Allow running directly as ``python scripts/migrate_sqlite_to_pg.py`` without
# requiring PYTHONPATH=. or editable install.
_REPO_ROOT = Path(__file__).resolve().parent.parent
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

import psycopg

from proofmesh import broadcasts, goldbach_policy, migrations
from proofmesh.checkpoint_log import emit_checkpoint, is_checkpoint_enabled
from proofmesh.db import TRIGGERS
from proofmesh.pg import (
    DEFAULT_DATABASE_ENV,
    PGConnection,
    validate_schema_name,
)
from proofmesh.schema import SCHEMA
from proofmesh.schema._source import base_schema_sql
from proofmesh.schema.verification import BACKFILL_WORKER_OWNERS

#: Tables owned by ProofMesh's migration framework and never copied/truncated.
BOOKKEEPING_TABLES: frozenset[str] = frozenset({migrations.MIGRATION_TABLE})

#: Legacy value upgrades that mirror ``proofmesh.migrations.MIGRATIONS``.
#: Migration 2 reshaped ``verifier_admissions.tier`` from shared/advanced to basic/heavy.
LEGACY_VALUE_REMAPS: dict[tuple[str, str], dict[str, str]] = {
    ("verifier_admissions", "tier"): {
        "shared": "basic",
        "advanced": "heavy",
    },
}

_LIBPQ_PASSWORD_RE = re.compile(
    r"(?i)(\bpassword\s*=\s*)(?:'(?:\\'|[^'])*'|[^\s]+)"
)

_SQLITE_MAX_VARS_CHUNK = 400


class MigrationError(RuntimeError):
    """Expected operational or validation failure during migration."""


# ---------------------------------------------------------------------------
# Security & identifier helpers
# ---------------------------------------------------------------------------


def quote_ident(ident: str) -> str:
    """Safely double-quote a SQL identifier for SQLite and PostgreSQL."""
    return '"' + ident.replace('"', '""') + '"'


def redact_dsn(dsn: str | None) -> str | None:
    """Return ``dsn`` with any password masked as ``***`` (never exposes secrets)."""
    if dsn is None:
        return None
    raw = str(dsn).strip()
    if not raw:
        return raw
    parsed = urlsplit(raw)
    if parsed.scheme:
        netloc = parsed.netloc
        if "@" in netloc:
            userinfo, hostinfo = netloc.rsplit("@", 1)
            if ":" in userinfo:
                username, _password = userinfo.split(":", 1)
                userinfo = f"{username}:***"
            netloc = f"{userinfo}@{hostinfo}"
        query = parsed.query
        if query:
            pairs = parse_qsl(query, keep_blank_values=True)
            redacted_pairs = [
                (k, "***" if k.lower() == "password" else v) for k, v in pairs
            ]
            query = urlencode(redacted_pairs)
        return urlunsplit(
            (parsed.scheme, netloc, parsed.path, query, parsed.fragment)
        )
    return _LIBPQ_PASSWORD_RE.sub(r"\1***", raw)


def resolve_dsn_safely(
    cli_dsn: str | None, *, required: bool = True
) -> str | None:
    """Resolve and validate a PostgreSQL DSN without ever echoing raw passwords."""
    raw = cli_dsn
    if raw is None or not str(raw).strip():
        raw = os.getenv(DEFAULT_DATABASE_ENV) or os.getenv("DATABASE_URL") or ""
    dsn = str(raw).strip()
    if not dsn:
        if not required:
            return None
        raise MigrationError(
            "PostgreSQL connection URL required: pass --database-url "
            f"or set {DEFAULT_DATABASE_ENV} / DATABASE_URL"
        )
    scheme = urlsplit(dsn).scheme.lower()
    if scheme not in ("postgresql", "postgres"):
        raise MigrationError(
            "ProofMesh requires a PostgreSQL URL (postgresql://...); "
            f"unsupported target: {redact_dsn(dsn)!r}"
        )
    return dsn


# ---------------------------------------------------------------------------
# Schema metadata models
# ---------------------------------------------------------------------------


def _canonical_type_kind(data_type: str, udt_name: str = "") -> str:
    dt = data_type.strip().lower()
    udt = udt_name.strip().lower()
    if dt == "boolean" or udt == "bool":
        return "boolean"
    if dt == "jsonb" or udt == "jsonb":
        return "jsonb"
    if dt == "json" or udt == "json":
        return "json"
    if dt == "bytea" or udt == "bytea":
        return "bytea"
    if dt in ("smallint", "integer", "bigint") or udt in ("int2", "int4", "int8"):
        return "int"
    if dt == "real" or udt == "float4":
        return "real"
    if dt in ("double precision", "float") or udt == "float8":
        return "float"
    if dt in ("numeric", "decimal") or udt == "numeric":
        return "numeric"
    return "text"


@dataclass(frozen=True)
class ColumnSpec:
    name: str
    data_type: str
    udt_name: str = ""
    nullable: bool = True
    has_default: bool = False
    is_identity: bool = False
    identity_always: bool = False
    ordinal_position: int = 0

    @property
    def is_required(self) -> bool:
        return not self.nullable and not self.has_default and not self.is_identity

    @property
    def canonical_kind(self) -> str:
        return _canonical_type_kind(self.data_type, self.udt_name)

    @property
    def is_text_collatable(self) -> bool:
        dt = self.data_type.strip().lower()
        udt = self.udt_name.strip().lower()
        return dt in ("text", "character varying", "character", "varchar", "bpchar") or udt in (
            "text",
            "varchar",
            "bpchar",
        )


@dataclass(frozen=True)
class ForeignKeySpec:
    constraint_name: str
    table: str
    ref_table: str
    columns: tuple[str, ...]
    ref_columns: tuple[str, ...]
    deferrable: bool = False


@dataclass(frozen=True)
class SequenceSpec:
    table: str
    column: str
    seq_schema: str
    seq_name: str

    @property
    def qualified(self) -> str:
        return f"{quote_ident(self.seq_schema)}.{quote_ident(self.seq_name)}"

    @property
    def display_name(self) -> str:
        return f"{self.seq_schema}.{self.seq_name}"


@dataclass(frozen=True)
class TableSpec:
    name: str
    columns: dict[str, ColumnSpec]
    primary_key: tuple[str, ...] = ()
    unique_keys: tuple[tuple[str, ...], ...] = ()
    foreign_keys: tuple[ForeignKeySpec, ...] = ()
    sequences: tuple[SequenceSpec, ...] = ()


@dataclass(frozen=True)
class PgSchemaInfo:
    schema_name: str
    tables: dict[str, TableSpec]


@dataclass(frozen=True)
class SqliteTableInfo:
    name: str
    columns: tuple[str, ...]
    primary_key: tuple[str, ...]
    row_count: int
    has_rowid: bool


@dataclass(frozen=True)
class TableColumnDiff:
    common: tuple[str, ...]
    pg_only_defaulted: tuple[str, ...]
    pg_only_required: tuple[str, ...]
    sqlite_only: tuple[str, ...]

    def to_dict(self) -> dict[str, list[str]]:
        return {
            "common": list(self.common),
            "pg_only_defaulted": list(self.pg_only_defaulted),
            "pg_only_required": list(self.pg_only_required),
            "sqlite_only": list(self.sqlite_only),
        }


@dataclass(frozen=True)
class SchemaDiff:
    migrated_tables: tuple[str, ...]
    missing_in_sqlite: tuple[str, ...]
    extra_in_sqlite: tuple[str, ...]
    column_diffs: dict[str, TableColumnDiff]
    blocking_missing_required: dict[str, tuple[str, ...]] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "migrated_tables": list(self.migrated_tables),
            "missing_in_sqlite": list(self.missing_in_sqlite),
            "extra_in_sqlite": list(self.extra_in_sqlite),
            "column_diffs": {
                tbl: diff.to_dict() for tbl, diff in self.column_diffs.items()
            },
            "blocking_missing_required": {
                tbl: list(cols)
                for tbl, cols in self.blocking_missing_required.items()
            },
        }


# ---------------------------------------------------------------------------
# SQLite read-only pre-flight & introspection
# ---------------------------------------------------------------------------


def open_sqlite_readonly(sqlite_path: Path) -> sqlite3.Connection:
    """Open ``sqlite_path`` strictly read-only via SQLite URI ``file:...?mode=ro``."""
    resolved = sqlite_path.expanduser().resolve()
    if not resolved.exists():
        raise MigrationError(f"SQLite file does not exist: {sqlite_path}")
    if not resolved.is_file():
        raise MigrationError(f"SQLite path is not a regular file: {sqlite_path}")
    uri = f"{resolved.as_uri()}?mode=ro"
    try:
        conn = sqlite3.connect(uri, uri=True)
    except sqlite3.Error as exc:
        raise MigrationError(
            f"failed to open SQLite database read-only ({sqlite_path}): {exc}"
        ) from exc
    conn.execute("PRAGMA query_only = ON")
    return conn


def check_sqlite_integrity(sq_conn: sqlite3.Connection) -> tuple[bool, list[str]]:
    """Run ``PRAGMA integrity_check`` and return ``(ok, messages)``."""
    rows = sq_conn.execute("PRAGMA integrity_check").fetchall()
    messages = [str(row[0]) for row in rows]
    ok = len(messages) == 1 and messages[0].lower() == "ok"
    return ok, messages


def introspect_sqlite(sq_conn: sqlite3.Connection) -> dict[str, SqliteTableInfo]:
    """Introspect all user tables, columns, PKs, row counts, and rowid availability."""
    table_rows = sq_conn.execute(
        "SELECT name FROM sqlite_master "
        "WHERE type = 'table' AND name NOT LIKE 'sqlite_%' "
        "ORDER BY name"
    ).fetchall()
    tables: dict[str, SqliteTableInfo] = {}
    for (table_name,) in table_rows:
        q_tbl = quote_ident(table_name)
        col_rows = sq_conn.execute(f"PRAGMA table_info({q_tbl})").fetchall()
        columns = tuple(str(row[1]) for row in col_rows)
        pk_pairs = sorted(
            ((int(row[5]), str(row[1])) for row in col_rows if int(row[5]) > 0),
            key=lambda item: item[0],
        )
        pk_cols = tuple(name for _, name in pk_pairs)
        row_count = int(sq_conn.execute(f"SELECT COUNT(*) FROM {q_tbl}").fetchone()[0])
        try:
            sq_conn.execute(f"SELECT rowid FROM {q_tbl} LIMIT 0").fetchall()
            has_rowid = True
        except sqlite3.OperationalError:
            has_rowid = False
        tables[table_name] = SqliteTableInfo(
            name=table_name,
            columns=columns,
            primary_key=pk_cols,
            row_count=row_count,
            has_rowid=has_rowid,
        )
    return tables


# ---------------------------------------------------------------------------
# Canonical PG DDL parser (offline dry-run fallback) & live PG catalog reader
# ---------------------------------------------------------------------------


def _split_top_level_commas(body: str) -> list[str]:
    parts: list[str] = []
    buf: list[str] = []
    depth = 0
    in_single = False
    in_double = False
    i = 0
    n = len(body)
    while i < n:
        ch = body[i]
        if in_single:
            buf.append(ch)
            if ch == "'":
                if i + 1 < n and body[i + 1] == "'":
                    buf.append(body[i + 1])
                    i += 2
                    continue
                in_single = False
        elif in_double:
            buf.append(ch)
            if ch == '"':
                if i + 1 < n and body[i + 1] == '"':
                    buf.append(body[i + 1])
                    i += 2
                    continue
                in_double = False
        else:
            if ch == "'":
                in_single = True
                buf.append(ch)
            elif ch == '"':
                in_double = True
                buf.append(ch)
            elif ch == "(":
                depth += 1
                buf.append(ch)
            elif ch == ")":
                depth = max(0, depth - 1)
                buf.append(ch)
            elif ch == "," and depth == 0:
                piece = "".join(buf).strip()
                if piece:
                    parts.append(piece)
                buf = []
                i += 1
                continue
            else:
                buf.append(ch)
        i += 1
    tail = "".join(buf).strip()
    if tail:
        parts.append(tail)
    return parts


def parse_canonical_pg_ddl(
    ddl_sql: str | None = None, *, schema_name: str = "public"
) -> PgSchemaInfo:
    """Parse ProofMesh's canonical PostgreSQL DDL into ``PgSchemaInfo``.

    Used for offline ``--dry-run`` (when no DSN is provided or the target PG
    schema has not been bootstrapped yet).
    """
    sql = (SCHEMA + "\n" + broadcasts.SCHEMA) if ddl_sql is None else ddl_sql
    # Strip line comments for clean parsing.
    cleaned = re.sub(r"--[^\n]*", "", sql)
    create_re = re.compile(
        r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(?:\"?(\w+)\"?\.)?\"?(\w+)\"?\s*\(",
        re.IGNORECASE,
    )
    tables: dict[str, TableSpec] = {}
    pos = 0
    while True:
        match = create_re.search(cleaned, pos)
        if match is None:
            break
        table_name = match.group(2)
        start = match.end()
        depth = 1
        i = start
        in_single = False
        while i < len(cleaned) and depth > 0:
            ch = cleaned[i]
            if in_single:
                if ch == "'":
                    if i + 1 < len(cleaned) and cleaned[i + 1] == "'":
                        i += 2
                        continue
                    in_single = False
            else:
                if ch == "'":
                    in_single = True
                elif ch == "(":
                    depth += 1
                elif ch == ")":
                    depth -= 1
            i += 1
        body = cleaned[start : i - 1]
        pos = i

        cols: dict[str, ColumnSpec] = {}
        pk_cols: list[str] = []
        unique_keys: list[tuple[str, ...]] = []
        fks: list[ForeignKeySpec] = []
        seqs: list[SequenceSpec] = []
        fk_idx = 0
        ordinal = 0

        for item in _split_top_level_commas(body):
            upper = item.upper()
            if re.match(r"^PRIMARY\s+KEY\s*\(", item, re.IGNORECASE):
                m_pk = re.search(r"PRIMARY\s+KEY\s*\(([^)]+)\)", item, re.IGNORECASE)
                if m_pk:
                    pk_cols = [c.strip().strip('"') for c in m_pk.group(1).split(",")]
                continue
            if re.match(r"^UNIQUE\s*\(", item, re.IGNORECASE):
                m_uq = re.search(r"UNIQUE\s*\(([^)]+)\)", item, re.IGNORECASE)
                if m_uq:
                    unique_keys.append(
                        tuple(c.strip().strip('"') for c in m_uq.group(1).split(","))
                    )
                continue
            if re.match(
                r"^(?:CHECK\s*\(|CONSTRAINT\s+|FOREIGN\s+KEY\s*\()",
                item,
                re.IGNORECASE,
            ):
                m_fk = re.search(
                    r"FOREIGN\s+KEY\s*\(([^)]+)\)\s+REFERENCES\s+\"?(\w+)\"?(?:\s*\(([^)]+)\))?",
                    item,
                    re.IGNORECASE,
                )
                if m_fk:
                    fk_idx += 1
                    src_cols = tuple(
                        c.strip().strip('"') for c in m_fk.group(1).split(",")
                    )
                    ref_table = m_fk.group(2)
                    ref_cols = (
                        tuple(c.strip().strip('"') for c in m_fk.group(3).split(","))
                        if m_fk.group(3)
                        else ()
                    )
                    fks.append(
                        ForeignKeySpec(
                            constraint_name=f"{table_name}_fk_{fk_idx}",
                            table=table_name,
                            ref_table=ref_table,
                            columns=src_cols,
                            ref_columns=ref_cols,
                            deferrable="DEFERRABLE" in upper and "NOT DEFERRABLE" not in upper,
                        )
                    )
                continue

            m_col = re.match(
                r'^"?(\w+)"?\s+(DOUBLE\s+PRECISION|CHARACTER\s+VARYING|\w+)(?:\s*\([^)]*\))?(.*)$',
                item,
                re.IGNORECASE | re.DOTALL,
            )
            if not m_col:
                continue
            ordinal += 1
            col_name = m_col.group(1)
            raw_type = re.sub(r"\s+", " ", m_col.group(2).strip()).lower()
            rest = m_col.group(3)
            rest_upper = rest.upper()

            is_serial = raw_type in ("serial", "bigserial", "smallserial")
            is_identity = "AS IDENTITY" in rest_upper
            identity_always = "GENERATED ALWAYS AS IDENTITY" in rest_upper
            if raw_type == "bigserial":
                data_type, udt_name = "bigint", "int8"
            elif raw_type == "serial":
                data_type, udt_name = "integer", "int4"
            elif raw_type == "smallserial":
                data_type, udt_name = "smallint", "int2"
            else:
                data_type, udt_name = raw_type, ""

            is_pk = "PRIMARY KEY" in rest_upper
            if is_pk:
                pk_cols.append(col_name)
            if re.search(r"\bUNIQUE\b", rest_upper):
                unique_keys.append((col_name,))

            nullable = not ("NOT NULL" in rest_upper or is_pk or is_serial or is_identity)
            has_default = bool(re.search(r"\bDEFAULT\b", rest_upper)) or is_serial

            cols[col_name] = ColumnSpec(
                name=col_name,
                data_type=data_type,
                udt_name=udt_name,
                nullable=nullable,
                has_default=has_default,
                is_identity=is_identity,
                identity_always=identity_always,
                ordinal_position=ordinal,
            )

            if is_serial or is_identity:
                seqs.append(
                    SequenceSpec(
                        table=table_name,
                        column=col_name,
                        seq_schema=schema_name,
                        seq_name=f"{table_name}_{col_name}_seq",
                    )
                )

            m_ref = re.search(
                r"\bREFERENCES\s+\"?(\w+)\"?(?:\s*\(([^)]+)\))?",
                rest,
                re.IGNORECASE,
            )
            if m_ref:
                fk_idx += 1
                ref_table = m_ref.group(1)
                ref_cols = (
                    tuple(c.strip().strip('"') for c in m_ref.group(2).split(","))
                    if m_ref.group(2)
                    else ()
                )
                fks.append(
                    ForeignKeySpec(
                        constraint_name=f"{table_name}_{col_name}_fkey",
                        table=table_name,
                        ref_table=ref_table,
                        columns=(col_name,),
                        ref_columns=ref_cols,
                        deferrable="DEFERRABLE" in rest_upper
                        and "NOT DEFERRABLE" not in rest_upper,
                    )
                )

        tables[table_name] = TableSpec(
            name=table_name,
            columns=cols,
            primary_key=tuple(pk_cols),
            unique_keys=tuple(unique_keys),
            foreign_keys=tuple(fks),
            sequences=tuple(seqs),
        )

    # Fill omitted ref_columns (SQL shorthand ``REFERENCES target_table``) from target PK.
    resolved_tables: dict[str, TableSpec] = {}
    for tname, tspec in tables.items():
        fixed_fks = []
        for fk in tspec.foreign_keys:
            if not fk.ref_columns and fk.ref_table in tables:
                fixed_fks.append(
                    ForeignKeySpec(
                        constraint_name=fk.constraint_name,
                        table=fk.table,
                        ref_table=fk.ref_table,
                        columns=fk.columns,
                        ref_columns=tables[fk.ref_table].primary_key,
                        deferrable=fk.deferrable,
                    )
                )
            else:
                fixed_fks.append(fk)
        resolved_tables[tname] = TableSpec(
            name=tspec.name,
            columns=tspec.columns,
            primary_key=tspec.primary_key,
            unique_keys=tspec.unique_keys,
            foreign_keys=tuple(fixed_fks),
            sequences=tspec.sequences,
        )
    return PgSchemaInfo(schema_name=schema_name, tables=resolved_tables)


def introspect_pg_schema(cur) -> PgSchemaInfo:
    """Introspect tables, columns, PKs, UQs, FKs, and owned sequences in ``current_schema()``."""
    cur.execute("SELECT current_schema()")
    schema_name = str(cur.fetchone()[0])

    cur.execute(
        "SELECT c.relname "
        "FROM pg_class c "
        "JOIN pg_namespace n ON n.oid = c.relnamespace "
        "WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') "
        "ORDER BY c.relname"
    )
    table_names = [str(row[0]) for row in cur.fetchall()]
    if not table_names:
        return PgSchemaInfo(schema_name=schema_name, tables={})

    cur.execute(
        "SELECT table_name, column_name, data_type, udt_name, is_nullable, "
        "       column_default, is_identity, identity_generation, ordinal_position "
        "FROM information_schema.columns "
        "WHERE table_schema = current_schema() "
        "ORDER BY table_name, ordinal_position"
    )
    cols_by_table: dict[str, dict[str, ColumnSpec]] = {t: {} for t in table_names}
    for row in cur.fetchall():
        tname = str(row[0])
        if tname not in cols_by_table:
            continue
        cname = str(row[1])
        cols_by_table[tname][cname] = ColumnSpec(
            name=cname,
            data_type=str(row[2]),
            udt_name=str(row[3] or ""),
            nullable=(str(row[4]).upper() == "YES"),
            has_default=(row[5] is not None),
            is_identity=(str(row[6] or "").upper() == "YES"),
            identity_always=(str(row[7] or "").upper() == "ALWAYS"),
            ordinal_position=int(row[8] or 0),
        )

    cur.execute(
        "SELECT cls.relname, att.attname, ord.n "
        "FROM pg_constraint con "
        "JOIN pg_class cls ON cls.oid = con.conrelid "
        "JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace "
        "JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS ord(attnum, n) ON TRUE "
        "JOIN pg_attribute att ON att.attrelid = cls.oid AND att.attnum = ord.attnum "
        "WHERE nsp.nspname = current_schema() AND con.contype = 'p' "
        "ORDER BY cls.relname, ord.n"
    )
    pks_by_table: dict[str, list[str]] = {t: [] for t in table_names}
    for row in cur.fetchall():
        tname = str(row[0])
        if tname in pks_by_table:
            pks_by_table[tname].append(str(row[1]))

    cur.execute(
        "SELECT cls.relname, con.conname, att.attname, ord.n "
        "FROM pg_constraint con "
        "JOIN pg_class cls ON cls.oid = con.conrelid "
        "JOIN pg_namespace nsp ON nsp.oid = cls.relnamespace "
        "JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS ord(attnum, n) ON TRUE "
        "JOIN pg_attribute att ON att.attrelid = cls.oid AND att.attnum = ord.attnum "
        "WHERE nsp.nspname = current_schema() AND con.contype = 'u' "
        "ORDER BY cls.relname, con.conname, ord.n"
    )
    uqs_grouped: dict[str, dict[str, list[str]]] = {t: {} for t in table_names}
    for row in cur.fetchall():
        tname = str(row[0])
        if tname in uqs_grouped:
            uqs_grouped[tname].setdefault(str(row[1]), []).append(str(row[2]))

    cur.execute(
        "SELECT src_cls.relname, con.conname, ref_cls.relname, "
        "       src_att.attname, ref_att.attname, ord.n, con.condeferrable "
        "FROM pg_constraint con "
        "JOIN pg_class src_cls ON src_cls.oid = con.conrelid "
        "JOIN pg_namespace src_nsp ON src_nsp.oid = src_cls.relnamespace "
        "JOIN pg_class ref_cls ON ref_cls.oid = con.confrelid "
        "JOIN pg_namespace ref_nsp ON ref_nsp.oid = ref_cls.relnamespace "
        "JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY "
        "     AS ord(src_attnum, ref_attnum, n) ON TRUE "
        "JOIN pg_attribute src_att "
        "     ON src_att.attrelid = src_cls.oid AND src_att.attnum = ord.src_attnum "
        "JOIN pg_attribute ref_att "
        "     ON ref_att.attrelid = ref_cls.oid AND ref_att.attnum = ord.ref_attnum "
        "WHERE src_nsp.nspname = current_schema() "
        "  AND ref_nsp.nspname = current_schema() "
        "  AND con.contype = 'f' "
        "ORDER BY src_cls.relname, con.conname, ord.n"
    )
    fks_grouped: dict[str, dict[str, dict[str, Any]]] = {t: {} for t in table_names}
    for row in cur.fetchall():
        tname = str(row[0])
        if tname not in fks_grouped:
            continue
        conname = str(row[1])
        entry = fks_grouped[tname].setdefault(
            conname,
            {
                "ref_table": str(row[2]),
                "columns": [],
                "ref_columns": [],
                "deferrable": bool(row[6]),
            },
        )
        entry["columns"].append(str(row[3]))
        entry["ref_columns"].append(str(row[4]))

    cur.execute(
        "SELECT tbl.relname, att.attname, seq_nsp.nspname, seq.relname "
        "FROM pg_class seq "
        "JOIN pg_namespace seq_nsp ON seq_nsp.oid = seq.relnamespace "
        "JOIN pg_depend dep ON dep.objid = seq.oid "
        "     AND dep.classid = 'pg_class'::regclass "
        "     AND dep.refclassid = 'pg_class'::regclass "
        "     AND dep.deptype IN ('a', 'i') "
        "     AND dep.refobjsubid > 0 "
        "JOIN pg_class tbl ON tbl.oid = dep.refobjid "
        "JOIN pg_namespace tbl_nsp ON tbl_nsp.oid = tbl.relnamespace "
        "JOIN pg_attribute att "
        "     ON att.attrelid = tbl.oid AND att.attnum = dep.refobjsubid "
        "WHERE seq.relkind = 'S' AND tbl_nsp.nspname = current_schema() "
        "ORDER BY tbl.relname, att.attname"
    )
    seqs_by_table: dict[str, list[SequenceSpec]] = {t: [] for t in table_names}
    for row in cur.fetchall():
        tname = str(row[0])
        if tname in seqs_by_table:
            seqs_by_table[tname].append(
                SequenceSpec(
                    table=tname,
                    column=str(row[1]),
                    seq_schema=str(row[2]),
                    seq_name=str(row[3]),
                )
            )

    tables: dict[str, TableSpec] = {}
    for tname in table_names:
        fks = tuple(
            ForeignKeySpec(
                constraint_name=cname,
                table=tname,
                ref_table=info["ref_table"],
                columns=tuple(info["columns"]),
                ref_columns=tuple(info["ref_columns"]),
                deferrable=info["deferrable"],
            )
            for cname, info in fks_grouped[tname].items()
        )
        uqs = tuple(tuple(cols) for cols in uqs_grouped[tname].values())
        tables[tname] = TableSpec(
            name=tname,
            columns=cols_by_table[tname],
            primary_key=tuple(pks_by_table[tname]),
            unique_keys=uqs,
            foreign_keys=fks,
            sequences=tuple(seqs_by_table[tname]),
        )
    return PgSchemaInfo(schema_name=schema_name, tables=tables)


# ---------------------------------------------------------------------------
# Schema diffing & FK topological sorting
# ---------------------------------------------------------------------------


def compute_schema_diff(
    sqlite_tables: dict[str, SqliteTableInfo],
    pg_schema: PgSchemaInfo,
    *,
    bookkeeping_tables: frozenset[str] = BOOKKEEPING_TABLES,
) -> SchemaDiff:
    """Compare SQLite source tables/columns against PostgreSQL target schema."""
    sq_names = set(sqlite_tables) - set(bookkeeping_tables)
    pg_names = set(pg_schema.tables) - set(bookkeeping_tables)

    migrated = tuple(sorted(sq_names & pg_names))
    missing_in_sqlite = tuple(sorted(pg_names - sq_names))
    extra_in_sqlite = tuple(sorted(sq_names - pg_names))

    column_diffs: dict[str, TableColumnDiff] = {}
    blocking: dict[str, tuple[str, ...]] = {}

    for tname in migrated:
        sq_cols = sqlite_tables[tname].columns
        sq_col_set = set(sq_cols)
        pg_cols = pg_schema.tables[tname].columns

        common = tuple(c for c in pg_cols if c in sq_col_set)
        pg_only_defaulted = tuple(
            c for c, spec in pg_cols.items() if c not in sq_col_set and not spec.is_required
        )
        pg_only_required = tuple(
            c for c, spec in pg_cols.items() if c not in sq_col_set and spec.is_required
        )
        sqlite_only = tuple(c for c in sq_cols if c not in pg_cols)

        column_diffs[tname] = TableColumnDiff(
            common=common,
            pg_only_defaulted=pg_only_defaulted,
            pg_only_required=pg_only_required,
            sqlite_only=sqlite_only,
        )
        if pg_only_required and sqlite_tables[tname].row_count > 0:
            blocking[tname] = pg_only_required

    return SchemaDiff(
        migrated_tables=migrated,
        missing_in_sqlite=missing_in_sqlite,
        extra_in_sqlite=extra_in_sqlite,
        column_diffs=column_diffs,
        blocking_missing_required=blocking,
    )


def topological_sort_tables(
    tables: Iterable[str], pg_schema: PgSchemaInfo
) -> tuple[list[str], list[str]]:
    """Order tables parent-first using PG foreign keys (deterministic Kahn sort).

    Self-referential FKs are ignored at the table level (handled row-by-row).
    Returns ``(ordered_tables, cycle_tables)``. Any tables involved in a
    multi-table FK cycle are appended in deterministic sorted order and listed
    in ``cycle_tables``.
    """
    table_set = set(tables)
    in_degree: dict[str, int] = {t: 0 for t in table_set}
    children: dict[str, set[str]] = {t: set() for t in table_set}

    for child in sorted(table_set):
        tspec = pg_schema.tables.get(child)
        if tspec is None:
            continue
        parents = {
            fk.ref_table
            for fk in tspec.foreign_keys
            if fk.ref_table in table_set and fk.ref_table != child
        }
        for parent in parents:
            if child not in children[parent]:
                children[parent].add(child)
                in_degree[child] += 1

    heap: list[str] = [t for t, deg in in_degree.items() if deg == 0]
    heapq.heapify(heap)
    ordered: list[str] = []

    while heap:
        node = heapq.heappop(heap)
        ordered.append(node)
        for dep in sorted(children[node]):
            in_degree[dep] -= 1
            if in_degree[dep] == 0:
                heapq.heappush(heap, dep)

    cycle_tables = sorted(t for t, deg in in_degree.items() if deg > 0)
    ordered.extend(cycle_tables)
    return ordered, cycle_tables


# ---------------------------------------------------------------------------
# Type normalization & canonical deterministic checksums
# ---------------------------------------------------------------------------


def _remap_legacy_value(
    table: str,
    col: str,
    value: Any,
    legacy_remaps: dict[str, int] | None = None,
) -> Any:
    mapping = LEGACY_VALUE_REMAPS.get((table, col))
    if mapping is not None and isinstance(value, str) and value in mapping:
        if legacy_remaps is not None:
            key = f"{table}.{col}"
            legacy_remaps[key] = legacy_remaps.get(key, 0) + 1
        return mapping[value]
    return value


def _coerce_bool(value: Any, *, table: str, col: str) -> bool:
    if isinstance(value, bool):
        return value
    if isinstance(value, int):
        if value in (0, 1):
            return bool(value)
        raise MigrationError(
            f"{table}.{col}: invalid integer value {value!r} for BOOLEAN column"
        )
    if isinstance(value, str):
        low = value.strip().lower()
        if low in ("1", "true", "t", "yes"):
            return True
        if low in ("0", "false", "f", "no"):
            return False
    raise MigrationError(
        f"{table}.{col}: cannot convert {value!r} to BOOLEAN"
    )


def _normalize_json_value(value: Any, *, table: str, col: str) -> str:
    if isinstance(value, (bytes, bytearray, memoryview)):
        try:
            text = bytes(value).decode("utf-8")
        except UnicodeDecodeError as exc:
            raise MigrationError(
                f"{table}.{col}: invalid UTF-8 in JSON column: {exc}"
            ) from exc
        parsed = _parse_json_str(text, table=table, col=col)
    elif isinstance(value, str):
        parsed = _parse_json_str(value, table=table, col=col)
    else:
        parsed = value
    normalized = _canonicalize_json_obj(parsed)
    return json.dumps(
        normalized, ensure_ascii=False, separators=(",", ":"), sort_keys=True
    )


def _parse_json_str(text: str, *, table: str, col: str) -> Any:
    try:
        return json.loads(text)
    except (TypeError, ValueError) as exc:
        raise MigrationError(
            f"{table}.{col}: invalid JSON payload: {exc}"
        ) from exc


def _canonicalize_json_obj(obj: Any) -> Any:
    if obj is None or isinstance(obj, (bool, int, str)):
        return obj
    if isinstance(obj, float):
        if obj == 0.0:
            return 0.0
        return obj
    if isinstance(obj, list):
        return [_canonicalize_json_obj(item) for item in obj]
    if isinstance(obj, dict):
        return {
            str(k): _canonicalize_json_obj(v)
            for k, v in sorted(obj.items(), key=lambda item: str(item[0]))
        }
    return obj


def _canonical_decimal_str(value: Any, *, table: str, col: str) -> str:
    if isinstance(value, bool):
        dec = Decimal(int(value))
    elif isinstance(value, Decimal):
        dec = value
    elif isinstance(value, int):
        dec = Decimal(value)
    elif isinstance(value, float):
        if not math.isfinite(value):
            raise MigrationError(
                f"{table}.{col}: non-finite float {value!r} for NUMERIC column"
            )
        dec = Decimal(str(value))
    elif isinstance(value, str):
        try:
            dec = Decimal(value.strip())
        except InvalidOperation as exc:
            raise MigrationError(
                f"{table}.{col}: invalid NUMERIC value {value!r}"
            ) from exc
    else:
        raise MigrationError(
            f"{table}.{col}: unsupported type {type(value).__name__} for NUMERIC"
        )
    if dec.is_nan() or dec.is_infinite():
        return str(dec)
    if dec == 0:
        return "0"
    if dec == dec.to_integral_value():
        return str(int(dec))
    text = format(dec.normalize(), "f")
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    return "0" if text in ("-0", "") else text


def normalize_value_for_pg(
    value: Any,
    col_spec: ColumnSpec,
    *,
    table: str,
    legacy_remaps: dict[str, int] | None = None,
) -> Any:
    """Convert one SQLite cell value into a PostgreSQL-compatible parameter."""
    if value is None:
        return None
    kind = col_spec.canonical_kind
    col = col_spec.name

    if kind == "boolean":
        return _coerce_bool(value, table=table, col=col)

    if kind in ("jsonb", "json"):
        return _normalize_json_value(value, table=table, col=col)

    if kind == "bytea":
        if isinstance(value, bytes):
            return value
        if isinstance(value, (bytearray, memoryview)):
            return bytes(value)
        if isinstance(value, str):
            return value.encode("utf-8")
        raise MigrationError(
            f"{table}.{col}: cannot convert {type(value).__name__} to BYTEA"
        )

    if kind == "int":
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, float):
            if math.isfinite(value) and value.is_integer():
                return int(value)
            raise MigrationError(
                f"{table}.{col}: non-integral float {value!r} for integer column"
            )
        if isinstance(value, str):
            try:
                return int(value.strip())
            except ValueError as exc:
                raise MigrationError(
                    f"{table}.{col}: invalid integer string {value!r}"
                ) from exc
        raise MigrationError(
            f"{table}.{col}: cannot convert {type(value).__name__} to integer"
        )

    if kind in ("real", "float"):
        if isinstance(value, bool):
            return float(int(value))
        if isinstance(value, (int, float, Decimal)):
            return float(value)
        if isinstance(value, str):
            try:
                return float(value.strip())
            except ValueError as exc:
                raise MigrationError(
                    f"{table}.{col}: invalid float string {value!r}"
                ) from exc
        raise MigrationError(
            f"{table}.{col}: cannot convert {type(value).__name__} to float"
        )

    if kind == "numeric":
        if isinstance(value, bool):
            return int(value)
        if isinstance(value, int):
            return value
        if isinstance(value, Decimal):
            return value
        if isinstance(value, float):
            if not math.isfinite(value):
                raise MigrationError(
                    f"{table}.{col}: non-finite float {value!r} for NUMERIC column"
                )
            return Decimal(str(value))
        if isinstance(value, str):
            try:
                return Decimal(value.strip())
            except InvalidOperation as exc:
                raise MigrationError(
                    f"{table}.{col}: invalid NUMERIC string {value!r}"
                ) from exc
        raise MigrationError(
            f"{table}.{col}: cannot convert {type(value).__name__} to NUMERIC"
        )

    # Default: text / varchar / unknown text-like type.
    if isinstance(value, (bytes, bytearray, memoryview)):
        try:
            text = bytes(value).decode("utf-8")
        except UnicodeDecodeError as exc:
            raise MigrationError(
                f"{table}.{col}: invalid UTF-8 bytes in TEXT column: {exc}"
            ) from exc
    elif isinstance(value, str):
        text = value
    else:
        text = str(value)
    if "\x00" in text:
        raise MigrationError(
            f"{table}.{col}: contains NUL byte (\\x00), unsupported by PostgreSQL TEXT"
        )
    return _remap_legacy_value(table, col, text, legacy_remaps=legacy_remaps)


def canonicalize_cell(
    value: Any,
    col_spec: ColumnSpec,
    *,
    table: str,
    source: str,
) -> Any:
    """Canonicalize a cell so SQLite and PostgreSQL hash identically."""
    if value is None:
        return None
    kind = col_spec.canonical_kind
    col = col_spec.name

    if kind == "boolean":
        return _coerce_bool(value, table=table, col=col)

    if kind in ("jsonb", "json"):
        if source == "sqlite":
            canonical_json = _normalize_json_value(value, table=table, col=col)
        else:
            # PG verification queries cast jsonb/json with ::text so string
            # scalars like '"hello"' stay JSON-encoded; also handle decoded
            # Python objects if a mock/caller supplies them directly.
            if isinstance(value, str):
                canonical_json = _normalize_json_value(value, table=table, col=col)
            else:
                canonical_json = json.dumps(
                    _canonicalize_json_obj(value),
                    ensure_ascii=False,
                    separators=(",", ":"),
                    sort_keys=True,
                )
        return ["json", canonical_json]

    if kind == "bytea":
        if isinstance(value, bytes):
            raw = value
        elif isinstance(value, (bytearray, memoryview)):
            raw = bytes(value)
        elif isinstance(value, str):
            raw = value.encode("utf-8")
        else:
            raise MigrationError(
                f"{table}.{col}: unexpected BYTEA value type {type(value).__name__}"
            )
        return ["bytes", base64.b64encode(raw).decode("ascii")]

    if kind == "int":
        return int(value)

    if kind == "numeric":
        return ["num", _canonical_decimal_str(value, table=table, col=col)]

    if kind in ("real", "float"):
        f = float(value)
        if math.isnan(f):
            return ["float", "NaN"]
        if math.isinf(f):
            return ["float", "Inf" if f > 0 else "-Inf"]
        if kind == "real":
            f = struct.unpack("!f", struct.pack("!f", f))[0]
        if f == 0.0:
            f = 0.0
        return f

    if isinstance(value, (bytes, bytearray, memoryview)):
        text = bytes(value).decode("utf-8")
    elif isinstance(value, str):
        text = value
    else:
        text = str(value)
    if source == "sqlite":
        text = _remap_legacy_value(table, col, text)
    return text


def choose_order_columns(
    table_spec: TableSpec, common_cols: tuple[str, ...]
) -> tuple[tuple[str, ...], bool]:
    """Select deterministic ordering columns for table checksum comparison.

    Returns ``(order_columns, is_unique_key)``.
    """
    common_set = set(common_cols)
    if table_spec.primary_key and all(c in common_set for c in table_spec.primary_key):
        return table_spec.primary_key, True
    for uk in table_spec.unique_keys:
        if uk and all(
            c in common_set and not table_spec.columns[c].nullable for c in uk
        ):
            return uk, True
    orderable = tuple(
        c
        for c in common_cols
        if table_spec.columns[c].canonical_kind not in ("json", "jsonb")
    )
    return orderable, False


def _order_by_clause(
    order_cols: Sequence[str], table_spec: TableSpec, *, dialect: str
) -> str:
    clauses = []
    for col in order_cols:
        q_col = quote_ident(col)
        col_spec = table_spec.columns[col]
        if col_spec.is_text_collatable:
            if dialect == "sqlite":
                clauses.append(f"CAST({q_col} AS TEXT) COLLATE BINARY ASC NULLS FIRST")
            else:
                clauses.append(f'{q_col} COLLATE "C" ASC NULLS FIRST')
        else:
            clauses.append(f"{q_col} ASC NULLS FIRST")
    return ", ".join(clauses)


def _hash_canonical_rows(
    table: str,
    common_cols: tuple[str, ...],
    table_spec: TableSpec,
    row_batches: Iterable[Sequence[Sequence[Any]]],
    *,
    source: str,
    order_cols: tuple[str, ...],
    is_unique_order: bool,
) -> tuple[int, str]:
    hasher = hashlib.sha256()
    header = json.dumps(
        {"table": table, "columns": list(common_cols)},
        separators=(",", ":"),
        ensure_ascii=False,
    ).encode("utf-8")
    hasher.update(header + b"\n")

    col_specs = [table_spec.columns[c] for c in common_cols]
    order_indices = [common_cols.index(c) for c in order_cols]
    total = 0

    if is_unique_order:
        for batch in row_batches:
            for row in batch:
                total += 1
                canonical = [
                    canonicalize_cell(val, spec, table=table, source=source)
                    for val, spec in zip(row, col_specs, strict=True)
                ]
                line = json.dumps(
                    canonical,
                    separators=(",", ":"),
                    ensure_ascii=False,
                    sort_keys=True,
                ).encode("utf-8")
                hasher.update(line + b"\n")
        return total, hasher.hexdigest()

    # Non-unique order (tables without PK/UQ): buffer consecutive rows that share
    # the same SQL order key and sort their canonical lines deterministically.
    pending_key: str | None = None
    pending_lines: list[bytes] = []

    def flush() -> None:
        nonlocal pending_lines
        if not pending_lines:
            return
        if len(pending_lines) > 1:
            pending_lines.sort()
        for line in pending_lines:
            hasher.update(line + b"\n")
        pending_lines = []

    for batch in row_batches:
        for row in batch:
            total += 1
            canonical = [
                canonicalize_cell(val, spec, table=table, source=source)
                for val, spec in zip(row, col_specs, strict=True)
            ]
            key_str = json.dumps(
                [canonical[idx] for idx in order_indices],
                separators=(",", ":"),
                ensure_ascii=False,
                sort_keys=True,
            )
            line = json.dumps(
                canonical,
                separators=(",", ":"),
                ensure_ascii=False,
                sort_keys=True,
            ).encode("utf-8")
            if pending_key is not None and key_str != pending_key:
                flush()
            pending_key = key_str
            pending_lines.append(line)
    flush()
    return total, hasher.hexdigest()


def compute_table_checksum_sqlite(
    sq_conn: sqlite3.Connection,
    table_spec: TableSpec,
    common_cols: tuple[str, ...],
    *,
    batch_size: int = 500,
    source_query: str | None = None,
) -> tuple[int, str, tuple[str, ...]]:
    """Stream a SQLite table in canonical order and compute its SHA-256 digest."""
    order_cols, is_unique = choose_order_columns(table_spec, common_cols)
    select_cols = ", ".join(quote_ident(c) for c in common_cols)
    order_clause = (
        f" ORDER BY {_order_by_clause(order_cols, table_spec, dialect='sqlite')}"
        if order_cols
        else ""
    )
    relation = f"({source_query})" if source_query else quote_ident(table_spec.name)
    sql = f"SELECT {select_cols} FROM {relation}{order_clause}"

    def batches():
        cur = sq_conn.execute(sql)
        try:
            while True:
                rows = cur.fetchmany(batch_size)
                if not rows:
                    break
                yield rows
        finally:
            cur.close()

    count, digest = _hash_canonical_rows(
        table_spec.name,
        common_cols,
        table_spec,
        batches(),
        source="sqlite",
        order_cols=order_cols,
        is_unique_order=is_unique,
    )
    return count, digest, order_cols


def compute_table_checksum_pg(
    pg_cur,
    table_spec: TableSpec,
    common_cols: tuple[str, ...],
    *,
    batch_size: int = 500,
    exclude_pk_values: tuple[str, Sequence[Any]] | None = None,
) -> tuple[int, str, tuple[str, ...]]:
    """Stream a PostgreSQL table in canonical order and compute its SHA-256 digest."""
    order_cols, is_unique = choose_order_columns(table_spec, common_cols)
    select_parts = []
    for col in common_cols:
        q_col = quote_ident(col)
        if table_spec.columns[col].canonical_kind in ("jsonb", "json"):
            select_parts.append(f"{q_col}::text")
        else:
            select_parts.append(q_col)
    select_cols = ", ".join(select_parts)
    order_clause = (
        f" ORDER BY {_order_by_clause(order_cols, table_spec, dialect='pg')}"
        if order_cols
        else ""
    )
    where_sql = ""
    params: tuple[Any, ...] | None = None
    if exclude_pk_values is not None:
        pk_col, excluded = exclude_pk_values
        excluded_list = list(excluded)
        if excluded_list:
            placeholders = ", ".join(["%s"] * len(excluded_list))
            where_sql = f" WHERE {quote_ident(pk_col)} NOT IN ({placeholders})"
            params = tuple(excluded_list)
    sql = (
        f"SELECT {select_cols} FROM {quote_ident(table_spec.name)}"
        f"{where_sql}{order_clause}"
    )

    def batches():
        if params is None:
            pg_cur.execute(sql)
        else:
            pg_cur.execute(sql, params)
        while True:
            rows = pg_cur.fetchmany(batch_size)
            if not rows:
                break
            yield rows

    count, digest = _hash_canonical_rows(
        table_spec.name,
        common_cols,
        table_spec,
        batches(),
        source="pg",
        order_cols=order_cols,
        is_unique_order=is_unique,
    )
    return count, digest, order_cols


# ---------------------------------------------------------------------------
# Self-referential FK row ordering & table copy
# ---------------------------------------------------------------------------


def order_self_referential_keys(
    rows: Sequence[tuple[Any, tuple[tuple[Any, ...], ...], tuple[tuple[Any, ...], ...]]],
) -> tuple[list[Any], list[Any]]:
    """Topologically order row keys parent-first for self-referential FKs.

    Each element of ``rows`` is ``(row_key, fk_tuples, ref_tuples)`` where
    ``fk_tuples[i]`` references ``ref_tuples[i]`` within the same table.

    Returns ``(ordered_keys, cycle_keys)``. ``ordered_keys`` contains all rows
    with non-cyclic rows first (parents before children) followed by any
    ``cycle_keys`` in deterministic sorted order.
    """
    if not rows:
        return [], []
    num_fks = len(rows[0][1])
    ref_maps: list[dict[tuple[Any, ...], Any]] = [{} for _ in range(num_fks)]
    for row_key, _fk_tuples, ref_tuples in rows:
        for i in range(num_fks):
            ref_val = ref_tuples[i]
            if all(v is not None for v in ref_val):
                ref_maps[i][ref_val] = row_key

    in_degree: dict[Any, int] = {row_key: 0 for row_key, _, _ in rows}
    dependents: dict[Any, set[Any]] = {row_key: set() for row_key, _, _ in rows}

    for row_key, fk_tuples, _ref_tuples in rows:
        parents: set[Any] = set()
        for i in range(num_fks):
            fk_val = fk_tuples[i]
            if any(v is None for v in fk_val):
                continue
            parent_key = ref_maps[i].get(fk_val)
            if parent_key is not None and parent_key != row_key:
                parents.add(parent_key)
        for parent_key in parents:
            dependents[parent_key].add(row_key)
            in_degree[row_key] += 1

    heap = [k for k, deg in in_degree.items() if deg == 0]
    heapq.heapify(heap)
    ordered: list[Any] = []

    while heap:
        key = heapq.heappop(heap)
        ordered.append(key)
        for child_key in sorted(dependents[key]):
            in_degree[child_key] -= 1
            if in_degree[child_key] == 0:
                heapq.heappush(heap, child_key)

    cycle_keys = sorted(k for k, deg in in_degree.items() if deg > 0)
    ordered.extend(cycle_keys)
    return ordered, cycle_keys


def _build_insert_sql(table_spec: TableSpec, common_cols: tuple[str, ...]) -> str:
    cols_sql = ", ".join(quote_ident(c) for c in common_cols)
    placeholders = ", ".join("%s" for _ in common_cols)
    override = ""
    if any(table_spec.columns[c].identity_always for c in common_cols):
        override = " OVERRIDING SYSTEM VALUE"
    return (
        f"INSERT INTO {quote_ident(table_spec.name)} ({cols_sql})"
        f"{override} VALUES ({placeholders})"
    )


def copy_table_to_pg(
    sq_conn: sqlite3.Connection,
    pg_cur,
    table_spec: TableSpec,
    sqlite_info: SqliteTableInfo,
    common_cols: tuple[str, ...],
    *,
    batch_size: int = 500,
    legacy_remaps: dict[str, int] | None = None,
) -> int:
    """Copy all rows of one table from SQLite to PostgreSQL in FK-safe order."""
    if not common_cols or sqlite_info.row_count == 0:
        return 0

    tname = table_spec.name
    q_tbl = quote_ident(tname)
    col_specs = [table_spec.columns[c] for c in common_cols]
    common_set = set(common_cols)
    insert_sql = _build_insert_sql(table_spec, common_cols)

    self_fks = [
        fk
        for fk in table_spec.foreign_keys
        if fk.ref_table == tname
        and all(c in common_set for c in fk.columns)
        and all(c in common_set for c in fk.ref_columns)
    ]

    if not self_fks:
        select_cols = ", ".join(quote_ident(c) for c in common_cols)
        if sqlite_info.has_rowid:
            order_suffix = " ORDER BY rowid ASC"
        else:
            order_cols, _ = choose_order_columns(table_spec, common_cols)
            order_suffix = (
                f" ORDER BY {_order_by_clause(order_cols, table_spec, dialect='sqlite')}"
                if order_cols
                else ""
            )
        select_sql = f"SELECT {select_cols} FROM {q_tbl}{order_suffix}"
        sq_cur = sq_conn.execute(select_sql)
        copied = 0
        try:
            while True:
                raw_batch = sq_cur.fetchmany(batch_size)
                if not raw_batch:
                    break
                pg_batch = [
                    tuple(
                        normalize_value_for_pg(
                            val, spec, table=tname, legacy_remaps=legacy_remaps
                        )
                        for val, spec in zip(row, col_specs, strict=True)
                    )
                    for row in raw_batch
                ]
                pg_cur.executemany(insert_sql, pg_batch)
                copied += len(pg_batch)
        finally:
            sq_cur.close()
        return copied

    return _copy_self_referential_table(
        sq_conn,
        pg_cur,
        table_spec,
        sqlite_info,
        common_cols,
        self_fks,
        insert_sql,
        batch_size=batch_size,
        legacy_remaps=legacy_remaps,
    )


def _copy_self_referential_table(
    sq_conn: sqlite3.Connection,
    pg_cur,
    table_spec: TableSpec,
    sqlite_info: SqliteTableInfo,
    common_cols: tuple[str, ...],
    self_fks: list[ForeignKeySpec],
    insert_sql: str,
    *,
    batch_size: int,
    legacy_remaps: dict[str, int] | None,
) -> int:
    tname = table_spec.name
    q_tbl = quote_ident(tname)
    col_specs = [table_spec.columns[c] for c in common_cols]
    col_index = {c: idx for idx, c in enumerate(common_cols)}

    use_rowid = sqlite_info.has_rowid
    key_cols = ("rowid",) if use_rowid else sqlite_info.primary_key
    if not key_cols:
        key_cols = table_spec.primary_key
    if not key_cols:
        raise MigrationError(
            f"{tname}: self-referential table has neither rowid nor primary key"
        )

    needed_cols: list[str] = list(key_cols)
    for fk in self_fks:
        for c in (*fk.columns, *fk.ref_columns):
            if c not in needed_cols:
                needed_cols.append(c)

    need_idx = {c: i for i, c in enumerate(needed_cols)}
    proj_sql = ", ".join(
        "rowid" if c == "rowid" else quote_ident(c) for c in needed_cols
    )
    key_rows_raw = sq_conn.execute(f"SELECT {proj_sql} FROM {q_tbl}").fetchall()

    topo_input = []
    for r in key_rows_raw:
        row_key = r[0] if len(key_cols) == 1 else tuple(r[need_idx[c]] for c in key_cols)
        fk_tuples = tuple(
            tuple(r[need_idx[c]] for c in fk.columns) for fk in self_fks
        )
        ref_tuples = tuple(
            tuple(r[need_idx[c]] for c in fk.ref_columns) for fk in self_fks
        )
        topo_input.append((row_key, fk_tuples, ref_tuples))

    ordered_keys, cycle_keys = order_self_referential_keys(topo_input)
    cycle_key_set = set(cycle_keys)

    # Determine whether cyclic rows can be broken by nulling nullable self-FK cols
    # during INSERT and restoring them via UPDATE once all rows are present.
    nullable_cycle_fk_cols: list[str] = []
    if cycle_key_set:
        fk_col_names = sorted({c for fk in self_fks for c in fk.columns})
        if all(table_spec.columns[c].nullable for c in fk_col_names) and table_spec.primary_key:
            nullable_cycle_fk_cols = fk_col_names

    select_cols_list = [
        *(["rowid"] if use_rowid else []),
        *(quote_ident(c) for c in common_cols),
    ]
    select_cols_sql = ", ".join(select_cols_list)
    pk_cols = table_spec.primary_key

    # Chunk fetches to stay safely below SQLITE_MAX_VARIABLE_NUMBER.
    key_width = len(key_cols)
    fetch_chunk = max(1, min(batch_size, _SQLITE_MAX_VARS_CHUNK // max(1, key_width)))
    deferred_updates: list[tuple[tuple[Any, ...], tuple[Any, ...]]] = []
    copied = 0

    for offset in range(0, len(ordered_keys), fetch_chunk):
        chunk_keys = ordered_keys[offset : offset + fetch_chunk]
        if key_width == 1:
            key_expr = "rowid" if key_cols[0] == "rowid" else quote_ident(key_cols[0])
            placeholders = ", ".join("?" for _ in chunk_keys)
            sql = f"SELECT {select_cols_sql} FROM {q_tbl} WHERE {key_expr} IN ({placeholders})"
            fetched = sq_conn.execute(sql, chunk_keys).fetchall()
        else:
            pred = " AND ".join(f"{quote_ident(c)} = ?" for c in key_cols)
            where_sql = " OR ".join(f"({pred})" for _ in chunk_keys)
            flat_params = [val for key in chunk_keys for val in key]
            sql = f"SELECT {select_cols_sql} FROM {q_tbl} WHERE {where_sql}"
            fetched = sq_conn.execute(sql, flat_params).fetchall()

        row_by_key: dict[Any, Sequence[Any]] = {}
        for full_row in fetched:
            if use_rowid:
                rk = full_row[0]
                payload = full_row[1:]
            else:
                rk = (
                    full_row[col_index[key_cols[0]]]
                    if key_width == 1
                    else tuple(full_row[col_index[c]] for c in key_cols)
                )
                payload = full_row
            row_by_key[rk] = payload

        pg_batch: list[tuple[Any, ...]] = []
        for rk in chunk_keys:
            raw_payload = row_by_key[rk]
            normalized = [
                normalize_value_for_pg(
                    val, spec, table=tname, legacy_remaps=legacy_remaps
                )
                for val, spec in zip(raw_payload, col_specs, strict=True)
            ]
            if rk in cycle_key_set and nullable_cycle_fk_cols:
                saved_fk_vals = tuple(
                    normalized[col_index[c]] for c in nullable_cycle_fk_cols
                )
                pk_vals = tuple(normalized[col_index[c]] for c in pk_cols)
                if any(v is not None for v in saved_fk_vals):
                    for c in nullable_cycle_fk_cols:
                        normalized[col_index[c]] = None
                    deferred_updates.append((saved_fk_vals, pk_vals))
            pg_batch.append(tuple(normalized))

        pg_cur.executemany(insert_sql, pg_batch)
        copied += len(pg_batch)

    if deferred_updates:
        set_sql = ", ".join(f"{quote_ident(c)} = %s" for c in nullable_cycle_fk_cols)
        where_pk = " AND ".join(f"{quote_ident(c)} = %s" for c in pk_cols)
        update_sql = f"UPDATE {q_tbl} SET {set_sql} WHERE {where_pk}"
        pg_cur.executemany(
            update_sql,
            [(*fk_vals, *pk_vals) for fk_vals, pk_vals in deferred_updates],
        )

    return copied


# ---------------------------------------------------------------------------
# Sequence reset & migration verification
# ---------------------------------------------------------------------------


def reset_pg_sequences(pg_cur, pg_schema: PgSchemaInfo) -> dict[str, dict[str, Any]]:
    """Reset every sequence owned by tables in ``pg_schema`` past ``MAX(col)``."""
    results: dict[str, dict[str, Any]] = {}
    for tname in sorted(pg_schema.tables):
        tspec = pg_schema.tables[tname]
        for seq in tspec.sequences:
            pg_cur.execute(
                f"SELECT MAX({quote_ident(seq.column)}) FROM {quote_ident(tname)}"
            )
            max_val = pg_cur.fetchone()[0]
            if max_val is not None:
                max_int = int(max_val)
            else:
                max_int = None
            if max_int is not None and max_int >= 1:
                set_val = max_int
                is_called = True
            else:
                set_val = 1
                is_called = False
            # RESTART is transactional. Consume the restart value when rows exist
            # to preserve the previous last_value/is_called contract.
            pg_cur.execute(f"ALTER SEQUENCE {seq.qualified} RESTART WITH {set_val}")
            if is_called:
                pg_cur.execute("SELECT nextval(%s::regclass)", (seq.qualified,))
            results[f"{tname}.{seq.column}"] = {
                "sequence": seq.display_name,
                "max_value": max_int,
                "setval": set_val,
                "is_called": is_called,
            }
    return results


def verify_pg_sequences(
    pg_cur, pg_schema: PgSchemaInfo
) -> tuple[bool, dict[str, dict[str, Any]]]:
    """Verify every owned sequence will generate a value strictly greater than MAX."""
    all_ok = True
    results: dict[str, dict[str, Any]] = {}
    for tname in sorted(pg_schema.tables):
        tspec = pg_schema.tables[tname]
        for seq in tspec.sequences:
            pg_cur.execute(
                f"SELECT MAX({quote_ident(seq.column)}) FROM {quote_ident(tname)}"
            )
            max_raw = pg_cur.fetchone()[0]
            max_val = int(max_raw) if max_raw is not None else None
            pg_cur.execute(f"SELECT last_value, is_called FROM {seq.qualified}")
            last_raw, is_called_raw = pg_cur.fetchone()
            last_value = int(last_raw)
            is_called = bool(is_called_raw)
            next_val = last_value + 1 if is_called else last_value
            if max_val is None:
                ok = True
            else:
                ok = next_val > max_val and (max_val < 1 or last_value >= max_val)
            if not ok:
                all_ok = False
            results[f"{tname}.{seq.column}"] = {
                "ok": ok,
                "sequence": seq.display_name,
                "max_value": max_val,
                "last_value": last_value,
                "is_called": is_called,
                "next_value": next_val,
            }
    return all_ok, results


def verify_schema_migrations(pg_cur) -> dict[str, Any]:
    """Verify ``schema_migrations`` matches ``proofmesh.migrations.MIGRATIONS``."""
    pg_cur.execute(
        f"SELECT version, name, checksum FROM {quote_ident(migrations.MIGRATION_TABLE)} "
        "ORDER BY version"
    )
    recorded = {
        int(row[0]): (str(row[1]), str(row[2] or "")) for row in pg_cur.fetchall()
    }
    baseline = recorded.get(migrations.BASELINE_VERSION)
    baseline_present = (
        baseline is not None and baseline[0] == migrations.BASELINE_NAME
    )

    missing_versions: list[int] = []
    checksum_mismatches: list[dict[str, Any]] = []
    expected_versions = {migrations.BASELINE_VERSION}

    for migration in migrations.MIGRATIONS:
        expected_versions.add(migration.version)
        entry = recorded.get(migration.version)
        expected_checksum = migration.checksum()
        if entry is None:
            missing_versions.append(migration.version)
            continue
        rec_name, rec_checksum = entry
        if rec_name != migration.name or rec_checksum != expected_checksum:
            checksum_mismatches.append(
                {
                    "version": migration.version,
                    "expected_name": migration.name,
                    "recorded_name": rec_name,
                    "expected_checksum": expected_checksum,
                    "recorded_checksum": rec_checksum,
                }
            )

    ahead_versions = sorted(v for v in recorded if v not in expected_versions)
    ok = baseline_present and not missing_versions and not checksum_mismatches
    return {
        "ok": ok,
        "baseline_present": baseline_present,
        "recorded_versions": sorted(recorded),
        "missing_versions": missing_versions,
        "checksum_mismatches": checksum_mismatches,
        "ahead_versions": ahead_versions,
    }


# ---------------------------------------------------------------------------
# Legacy sidecar discovery & import (goldbach_policy.import_legacy_settings)
# ---------------------------------------------------------------------------


def discover_legacy_sidecars(
    legacy_state_dir: Path, sqlite_path: Path
) -> dict[str, tuple[Path, Path, dict[str, Any]]]:
    """Discover and validate legacy Goldbach JSON sidecars compatible with ``import_legacy_settings``.

    Returns ``{name: (state_path_prefix, file_path, parsed_dict)}`` for ``name``
    in ``('pool', 'policy')``.
    """
    state_dir = legacy_state_dir.expanduser().resolve()
    if not state_dir.exists() or not state_dir.is_dir():
        raise MigrationError(
            f"--legacy-state-dir must be an existing directory: {legacy_state_dir}"
        )
    prefixes = [
        state_dir / sqlite_path.name,
        state_dir / "proofmesh.state",
    ]
    found: dict[str, tuple[Path, Path, dict[str, Any]]] = {}
    for name in ("pool", "policy"):
        for prefix in prefixes:
            candidate = prefix.with_name(f"{prefix.name}.goldbach-{name}.json")
            try:
                fd = os.open(candidate, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
            except FileNotFoundError:
                continue
            except OSError as exc:
                raise MigrationError(
                    f"failed to open legacy sidecar {candidate}: {exc}"
                ) from exc
            with os.fdopen(fd, encoding="utf-8") as stream:
                try:
                    value = json.load(stream)
                except ValueError as exc:
                    raise MigrationError(
                        f"invalid JSON in legacy sidecar {candidate}: {exc}"
                    ) from exc
            if not isinstance(value, dict):
                raise MigrationError(
                    f"expected a JSON object in legacy sidecar {candidate}"
                )
            found[name] = (prefix, candidate, value)
            break
    return found


def import_legacy_sidecars(
    pg_adapter,
    sidecars: dict[str, tuple[Path, Path, dict[str, Any]]],
) -> list[str]:
    """Import discovered legacy Goldbach sidecars via ``goldbach_policy.import_legacy_settings``."""
    if not sidecars:
        return []
    before = {
        str(row[0])
        for row in pg_adapter.execute(
            "SELECT name FROM runtime_settings WHERE name IN ('pool','policy')"
        ).fetchall()
    }
    seen_prefixes: list[Path] = []
    for prefix, _fpath, _payload in sidecars.values():
        if prefix not in seen_prefixes:
            seen_prefixes.append(prefix)
    for prefix in seen_prefixes:
        goldbach_policy.import_legacy_settings(pg_adapter, prefix)
    after = {
        str(row[0])
        for row in pg_adapter.execute(
            "SELECT name FROM runtime_settings WHERE name IN ('pool','policy')"
        ).fetchall()
    }
    return sorted(after - before)


# ---------------------------------------------------------------------------
# PostgreSQL helpers
# ---------------------------------------------------------------------------


def _as_pg_adapter(raw_conn):
    if hasattr(raw_conn, "executescript"):
        return raw_conn
    return PGConnection(raw_conn)


def _schema_exists(cur, schema: str) -> bool:
    cur.execute(
        "SELECT 1 FROM information_schema.schemata WHERE schema_name = %s",
        (schema,),
    )
    return cur.fetchone() is not None


def _non_empty_pg_tables(
    cur, pg_schema: PgSchemaInfo
) -> dict[str, int]:
    non_empty: dict[str, int] = {}
    for tname in sorted(pg_schema.tables):
        if tname in BOOKKEEPING_TABLES:
            continue
        cur.execute(f"SELECT COUNT(*) FROM {quote_ident(tname)}")
        count = int(cur.fetchone()[0])
        if count > 0:
            non_empty[tname] = count
    return non_empty


def _require_empty_pg_target(cur, pg_schema: PgSchemaInfo) -> None:
    non_empty = _non_empty_pg_tables(cur, pg_schema)
    if non_empty:
        summary = ", ".join(f"{name} ({count} rows)" for name, count in non_empty.items())
        raise MigrationError(
            "Refusing to migrate into non-empty PostgreSQL target "
            f"without --truncate. Non-empty tables: {summary}"
        )


def _bootstrap_pg_schema(pg_adapter) -> tuple[migrations.Migration, ...]:
    """Initialize PG target via ProofMesh's canonical DDL, triggers, and migrations."""
    pg_adapter.executescript(base_schema_sql())
    applied = migrations.apply_pending(pg_adapter)
    if applied:
        pg_adapter.executescript(TRIGGERS)
    return applied


def _expected_worker_owners(sqlite_tables: dict[str, SqliteTableInfo]) -> str:
    """Project the source rows that should exist in PG after backfill."""
    workers = sqlite_tables["verifier_workers"]
    member = "member_id" if "member_id" in workers.columns else "NULL"
    derived = f"SELECT worker_id, {member} AS member_id, NULL AS first_seen_at FROM verifier_workers"
    owners = sqlite_tables.get("verifier_worker_owners")
    if not owners or not owners.row_count:
        return derived
    owner_member = "member_id" if "member_id" in owners.columns else "NULL"
    first_seen = "first_seen_at" if "first_seen_at" in owners.columns else "NULL"
    return f"""SELECT worker_id, {owner_member} AS member_id, {first_seen} AS first_seen_at
               FROM verifier_worker_owners
               UNION ALL {derived}
               WHERE NOT EXISTS (SELECT 1 FROM verifier_worker_owners o
                   WHERE o.worker_id COLLATE BINARY = verifier_workers.worker_id)"""


def _run_verification(
    sq_conn: sqlite3.Connection,
    pg_cur,
    sqlite_tables: dict[str, SqliteTableInfo],
    pg_schema: PgSchemaInfo,
    diff: SchemaDiff,
    *,
    batch_size: int,
    sidecars: dict[str, tuple[Path, Path, dict[str, Any]]],
    imported_legacy_keys: list[str],
) -> dict[str, Any]:
    tables_report: dict[str, Any] = {}
    all_tables_ok = True

    # If runtime_settings existed in SQLite AND sidecars added extra keys, exclude
    # only the sidecar-added keys when comparing runtime_settings against SQLite.
    sidecar_extra_keys = list(imported_legacy_keys)
    if not sidecar_extra_keys and sidecars and "runtime_settings" in sqlite_tables:
        sq_rt_keys = {
            str(r[0])
            for r in sq_conn.execute("SELECT name FROM runtime_settings").fetchall()
        }
        sidecar_extra_keys = sorted(k for k in sidecars if k not in sq_rt_keys)

    tables_to_verify = set(diff.migrated_tables)
    workers = sqlite_tables.get("verifier_workers")
    verify_backfill = workers is not None and workers.row_count > 0
    if verify_backfill:
        if "verifier_worker_owners" not in pg_schema.tables:
            raise MigrationError("target PostgreSQL schema is missing verifier_worker_owners")
        tables_to_verify.add("verifier_worker_owners")

    for tname in sorted(tables_to_verify):
        tspec = pg_schema.tables[tname]
        source_query = None
        if tname == "verifier_worker_owners" and verify_backfill:
            common_cols = ("worker_id", "member_id", "first_seen_at")
            source_query = _expected_worker_owners(sqlite_tables)
        else:
            common_cols = diff.column_diffs[tname].common
        sq_count, sq_sha, order_cols = compute_table_checksum_sqlite(
            sq_conn, tspec, common_cols, batch_size=batch_size, source_query=source_query
        )
        exclude_filter = None
        if tname == "runtime_settings" and sidecar_extra_keys:
            exclude_filter = ("name", sidecar_extra_keys)
        pg_count, pg_sha, _ = compute_table_checksum_pg(
            pg_cur,
            tspec,
            common_cols,
            batch_size=batch_size,
            exclude_pk_values=exclude_filter,
        )
        table_ok = sq_count == pg_count and sq_sha == pg_sha
        if not table_ok:
            all_tables_ok = False
        tables_report[tname] = {
            "ok": table_ok,
            "sqlite_count": sq_count,
            "pg_count": pg_count,
            "sqlite_sha256": sq_sha,
            "pg_sha256": pg_sha,
            "order_columns": list(order_cols),
        }

    legacy_settings_ok = True
    legacy_settings_check: dict[str, Any] = {}
    if sidecars and "runtime_settings" in pg_schema.tables:
        for name in sorted(sidecars):
            _prefix, fpath, expected_obj = sidecars[name]
            pg_cur.execute(
                "SELECT value, version FROM runtime_settings WHERE name = %s",
                (name,),
            )
            row = pg_cur.fetchone()
            if row is None:
                legacy_settings_ok = False
                legacy_settings_check[name] = {
                    "ok": False,
                    "source": str(fpath),
                    "reason": "missing in runtime_settings",
                }
            else:
                try:
                    actual_obj = json.loads(str(row[0]))
                except ValueError:
                    actual_obj = None
                # If SQLite already had this key, SQLite took precedence.
                key_in_sqlite = False
                if "runtime_settings" in sqlite_tables:
                    sq_row = sq_conn.execute(
                        "SELECT 1 FROM runtime_settings WHERE name = ?", (name,)
                    ).fetchone()
                    key_in_sqlite = sq_row is not None
                matched = key_in_sqlite or (actual_obj == expected_obj)
                if not matched:
                    legacy_settings_ok = False
                legacy_settings_check[name] = {
                    "ok": matched,
                    "source": str(fpath),
                    "version": int(row[1]),
                    "from_sqlite_precedence": key_in_sqlite,
                }

    seq_ok, seq_report = verify_pg_sequences(pg_cur, pg_schema)
    mig_report = verify_schema_migrations(pg_cur)

    overall_ok = (
        all_tables_ok
        and legacy_settings_ok
        and seq_ok
        and bool(mig_report["ok"])
    )
    verification: dict[str, Any] = {
        "ok": overall_ok,
        "tables": tables_report,
        "sequences": seq_report,
        "schema_migrations": mig_report,
    }
    if legacy_settings_check:
        verification["legacy_settings"] = legacy_settings_check
    return verification


# ---------------------------------------------------------------------------
# End-to-end orchestration
# ---------------------------------------------------------------------------


def run_migration(
    *,
    sqlite_path: Path,
    database_url: str | None = None,
    schema: str | None = None,
    dry_run: bool = False,
    verify_only: bool = False,
    truncate: bool = False,
    batch_size: int = 500,
    legacy_state_dir: Path | None = None,
    pg_connect: Callable[[str], Any] | None = None,
) -> tuple[int, dict[str, Any]]:
    """Run dry-run, verify-only, or atomic SQLite -> PostgreSQL migration."""
    if dry_run and verify_only:
        raise MigrationError("--dry-run and --verify-only cannot be used together")
    if verify_only and truncate:
        raise MigrationError("--truncate cannot be used with --verify-only")
    if batch_size < 1:
        raise MigrationError("--batch-size must be >= 1")

    resolved_schema = schema if schema is not None else (os.getenv("PROOFMESH_DB_SCHEMA") or None)
    if resolved_schema is not None:
        resolved_schema = validate_schema_name(resolved_schema)

    mode = "dry_run" if dry_run else ("verify_only" if verify_only else "migrate")
    started_ts = time.monotonic()
    started_iso = datetime.now(UTC).isoformat()

    resolved_dsn = resolve_dsn_safely(database_url, required=not dry_run)
    redacted_dsn = redact_dsn(resolved_dsn)

    report: dict[str, Any] = {
        "status": "error",
        "mode": mode,
        "started_at": started_iso,
        "finished_at": None,
        "duration_seconds": 0.0,
        "sqlite_path": str(sqlite_path),
        "sqlite_integrity": None,
        "database_url": redacted_dsn,
        "schema": resolved_schema,
        "truncate": bool(truncate),
        "batch_size": int(batch_size),
        "schema_diff": None,
        "table_order": [],
        "cycles": [],
        "sqlite_row_counts": {},
        "legacy_state": None,
        "legacy_remaps": {},
        "migration": None,
        "verification": None,
        "errors": [],
    }

    connect_fn = (
        pg_connect
        if pg_connect is not None
        else (lambda dsn: psycopg.connect(dsn, autocommit=False))
    )

    sq_conn: sqlite3.Connection | None = None
    pg_raw = None

    try:
        # 1. Pre-flight SQLite checks (read-only open + PRAGMA integrity_check).
        sq_conn = open_sqlite_readonly(sqlite_path)
        integrity_ok, integrity_msgs = check_sqlite_integrity(sq_conn)
        report["sqlite_integrity"] = (
            "ok" if integrity_ok else "; ".join(integrity_msgs)
        )
        if not integrity_ok:
            raise MigrationError(
                f"SQLite PRAGMA integrity_check failed: {report['sqlite_integrity']}"
            )

        sqlite_tables = introspect_sqlite(sq_conn)
        report["sqlite_row_counts"] = {
            tname: info.row_count for tname, info in sqlite_tables.items()
        }

        sidecars: dict[str, tuple[Path, Path, dict[str, Any]]] = {}
        if legacy_state_dir is not None:
            sidecars = discover_legacy_sidecars(legacy_state_dir, sqlite_path)
            report["legacy_state"] = {
                "dir": str(legacy_state_dir),
                "sidecars_found": {
                    name: str(fpath) for name, (_p, fpath, _val) in sidecars.items()
                },
                "imported_keys": [],
            }

        # 2. Dry-run mode (never mutates PG).
        if dry_run:
            pg_schema: PgSchemaInfo | None = None
            pg_non_empty: dict[str, int] = {}
            pg_initialized = False
            if resolved_dsn is not None:
                pg_raw = connect_fn(resolved_dsn)
                with pg_raw.cursor() as cur:
                    cur.execute("SET TRANSACTION READ ONLY")
                    try:
                        schema_ready = True
                        if resolved_schema:
                            if _schema_exists(cur, resolved_schema):
                                cur.execute(
                                    f"SET LOCAL search_path TO {quote_ident(resolved_schema)}, public"
                                )
                            else:
                                schema_ready = False
                        if schema_ready:
                            introspected = introspect_pg_schema(cur)
                            if introspected.tables:
                                pg_schema = introspected
                                pg_initialized = True
                                pg_non_empty = _non_empty_pg_tables(cur, pg_schema)
                    finally:
                        pg_raw.rollback()

            if pg_schema is None:
                pg_schema = parse_canonical_pg_ddl(
                    schema_name=resolved_schema or "public"
                )
            report["schema"] = pg_schema.schema_name
            diff = compute_schema_diff(sqlite_tables, pg_schema)
            order, cycles = topological_sort_tables(diff.migrated_tables, pg_schema)
            report["schema_diff"] = diff.to_dict()
            report["table_order"] = order
            report["cycles"] = cycles
            report["pg_target_initialized"] = pg_initialized
            report["pg_non_empty_tables"] = pg_non_empty

            if diff.blocking_missing_required:
                raise MigrationError(
                    "SQLite source is missing required non-default PG columns: "
                    f"{diff.blocking_missing_required}"
                )
            if pg_non_empty and not truncate:
                report["warnings"] = [
                    "Target PostgreSQL tables are non-empty; pass --truncate to replace existing data: "
                    + ", ".join(f"{k}={v}" for k, v in sorted(pg_non_empty.items()))
                ]
            report["status"] = "ok"
            return 0, report

        # 3. Verify-only mode (read-only PG connection, zero writes).
        if verify_only:
            assert resolved_dsn is not None
            pg_raw = connect_fn(resolved_dsn)
            with pg_raw.cursor() as cur:
                cur.execute("SET TRANSACTION READ ONLY")
                try:
                    if resolved_schema:
                        if not _schema_exists(cur, resolved_schema):
                            raise MigrationError(
                                f"target PostgreSQL schema does not exist: {resolved_schema}"
                            )
                        cur.execute(
                            f"SET LOCAL search_path TO {quote_ident(resolved_schema)}, public"
                        )
                    pg_schema = introspect_pg_schema(cur)
                    if not pg_schema.tables:
                        raise MigrationError(
                            f"target PostgreSQL schema {pg_schema.schema_name!r} has no tables"
                        )
                    report["schema"] = pg_schema.schema_name
                    diff = compute_schema_diff(sqlite_tables, pg_schema)
                    order, cycles = topological_sort_tables(
                        diff.migrated_tables, pg_schema
                    )
                    report["schema_diff"] = diff.to_dict()
                    report["table_order"] = order
                    report["cycles"] = cycles

                    verification = _run_verification(
                        sq_conn,
                        cur,
                        sqlite_tables,
                        pg_schema,
                        diff,
                        batch_size=batch_size,
                        sidecars=sidecars,
                        imported_legacy_keys=[],
                    )
                    report["verification"] = verification
                finally:
                    pg_raw.rollback()

            if verification["ok"]:
                report["status"] = "ok"
                return 0, report
            report["errors"].append("post-migration verification failed")
            return 1, report

        # 4. Full atomic migration mode.
        assert resolved_dsn is not None
        pg_raw = connect_fn(resolved_dsn)

        # 4a. Non-destructive pre-check: refuse non-empty target without --truncate
        #     BEFORE running any DDL/bootstrap mutations.
        with pg_raw.cursor() as cur:
            cur.execute("SET TRANSACTION READ ONLY")
            try:
                schema_exists = True
                if resolved_schema:
                    schema_exists = _schema_exists(cur, resolved_schema)
                    if schema_exists:
                        cur.execute(
                            f"SET LOCAL search_path TO {quote_ident(resolved_schema)}, public"
                        )
                if schema_exists and not truncate:
                    _require_empty_pg_target(cur, introspect_pg_schema(cur))
            finally:
                pg_raw.rollback()

        # 4b. Single atomic transaction: schema init + disable user triggers +
        #     optional truncate + FK-safe copy + re-enable triggers + sequence
        #     reset + optional legacy sidecar import + verification.
        legacy_remaps: dict[str, int] = {}
        imported_legacy_keys: list[str] = []
        migration_tables_report: dict[str, Any] = {}
        total_rows_copied = 0

        try:
            with pg_raw.cursor() as cur:
                # The locked recheck must see writes committed while waiting.
                cur.execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
                if resolved_schema:
                    cur.execute(
                        "SELECT pg_advisory_xact_lock(hashtext(%s))",
                        (resolved_schema,),
                    )
                    cur.execute(
                        f"CREATE SCHEMA IF NOT EXISTS {quote_ident(resolved_schema)}"
                    )
                    cur.execute(
                        f"SET LOCAL search_path TO {quote_ident(resolved_schema)}, public"
                    )
                else:
                    cur.execute(
                        "SELECT pg_advisory_xact_lock(hashtext(current_schema()))"
                    )

                if not truncate:
                    existing_schema = introspect_pg_schema(cur)
                    existing_tables = sorted(existing_schema.tables.keys() - BOOKKEEPING_TABLES)
                    if existing_tables:
                        # Also block writers that don't use the schema advisory lock.
                        table_list = ", ".join(quote_ident(name) for name in existing_tables)
                        cur.execute(f"LOCK TABLE {table_list} IN SHARE ROW EXCLUSIVE MODE")
                    _require_empty_pg_target(cur, existing_schema)

                pg_adapter = _as_pg_adapter(pg_raw)
                applied_migs = _bootstrap_pg_schema(pg_adapter)

                pg_schema = introspect_pg_schema(cur)
                report["schema"] = pg_schema.schema_name
                diff = compute_schema_diff(sqlite_tables, pg_schema)
                if diff.blocking_missing_required:
                    raise MigrationError(
                        "SQLite source is missing required non-default PG columns: "
                        f"{diff.blocking_missing_required}"
                    )

                order, cycles = topological_sort_tables(
                    diff.migrated_tables, pg_schema
                )
                report["schema_diff"] = diff.to_dict()
                report["table_order"] = order
                report["cycles"] = cycles

                # Disable USER triggers (keeps FK constraint triggers active!).
                data_tables = sorted(
                    t for t in pg_schema.tables if t not in BOOKKEEPING_TABLES
                )
                # Snapshot modes under the table locks. ENABLE TRIGGER USER would
                # opt disabled installations into event capture and also turn
                # replica-only triggers into ordinary triggers.
                if data_tables:
                    table_list = ", ".join(quote_ident(name) for name in data_tables)
                    cur.execute(f"LOCK TABLE {table_list} IN SHARE ROW EXCLUSIVE MODE")
                cur.execute("""SELECT c.relname, t.tgname, t.tgenabled
                    FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
                    WHERE c.relnamespace=current_schema()::regnamespace
                      AND NOT t.tgisinternal AND t.tgenabled <> 'D'
                    ORDER BY c.relname, t.tgname""")
                triggers = [(quote_ident(table), quote_ident(name), mode)
                            for table, name, mode in cur.fetchall() if table in data_tables]
                for table, name, _ in triggers:
                    cur.execute(f"ALTER TABLE {table} DISABLE TRIGGER {name}")

                if truncate and data_tables:
                    trunc_list = ", ".join(quote_ident(t) for t in data_tables)
                    cur.execute(
                        f"TRUNCATE TABLE {trunc_list} RESTART IDENTITY CASCADE"
                    )

                cur.execute("SET CONSTRAINTS ALL DEFERRED")

                for tname in order:
                    t_start = time.monotonic()
                    tspec = pg_schema.tables[tname]
                    common_cols = diff.column_diffs[tname].common
                    copied = copy_table_to_pg(
                        sq_conn,
                        cur,
                        tspec,
                        sqlite_tables[tname],
                        common_cols,
                        batch_size=batch_size,
                        legacy_remaps=legacy_remaps,
                    )
                    total_rows_copied += copied
                    migration_tables_report[tname] = {
                        "rows_copied": copied,
                        "duration_seconds": round(time.monotonic() - t_start, 6),
                    }

                for table, name, mode in triggers:
                    enable = {"O": "ENABLE", "R": "ENABLE REPLICA", "A": "ENABLE ALWAYS"}[mode]
                    cur.execute(f"ALTER TABLE {table} {enable} TRIGGER {name}")

                cur.execute(BACKFILL_WORKER_OWNERS)
                sequences_reset = reset_pg_sequences(cur, pg_schema)

                if sidecars:
                    imported_legacy_keys = import_legacy_sidecars(pg_adapter, sidecars)
                    if report["legacy_state"] is not None:
                        report["legacy_state"]["imported_keys"] = imported_legacy_keys

                report["legacy_remaps"] = legacy_remaps
                report["migration"] = {
                    "total_rows_copied": total_rows_copied,
                    "applied_migrations": [m.version for m in applied_migs],
                    "tables": migration_tables_report,
                    "sequences_reset": sequences_reset,
                }
                verification = _run_verification(
                    sq_conn,
                    cur,
                    sqlite_tables,
                    pg_schema,
                    diff,
                    batch_size=batch_size,
                    sidecars=sidecars,
                    imported_legacy_keys=imported_legacy_keys,
                )
                report["verification"] = verification

            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="pm-migrate",
                    layer="migration",
                    flow="migration",
                    stage="migrate.phase.done",
                    outcome="ok" if verification["ok"] else "error",
                    elapsed_ms=(time.monotonic() - started_ts) * 1000.0,
                    detail={
                        "phase": "verify",
                        "schema": report["schema"],
                        "ok": bool(verification["ok"]),
                        "tables_checked": len(verification.get("tables") or {}),
                        "sequences_checked": len(verification.get("sequences") or {}),
                    },
                )
            if not verification["ok"]:
                raise MigrationError("migration verification failed before commit")

            pg_raw.commit()
            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="pm-migrate",
                    layer="migration",
                    flow="migration",
                    stage="migrate.phase.done",
                    outcome="ok",
                    elapsed_ms=(time.monotonic() - started_ts) * 1000.0,
                    detail={
                        "phase": "commit",
                        "schema": report["schema"],
                        "total_rows_copied": total_rows_copied,
                        "tables_copied": len(migration_tables_report),
                        "sequences_reset": len(sequences_reset),
                    },
                )
        except BaseException:
            with suppress(psycopg.Error, OSError, RuntimeError):
                pg_raw.rollback()
            raise

        report["status"] = "ok"
        return 0, report

    except MigrationError as exc:
        report["errors"].append(str(exc))
        return 1, report
    except (psycopg.Error, sqlite3.Error, OSError, ValueError, TypeError, RuntimeError) as exc:
        # Redact DSN defensively in case any driver error includes the raw DSN.
        msg = str(exc)
        if resolved_dsn and resolved_dsn in msg:
            msg = msg.replace(resolved_dsn, redacted_dsn or "***")
        report["errors"].append(f"{type(exc).__name__}: {msg}")
        return 1, report
    finally:
        report["finished_at"] = datetime.now(UTC).isoformat()
        report["duration_seconds"] = round(time.monotonic() - started_ts, 6)
        if pg_raw is not None:
            with suppress(psycopg.Error, OSError, RuntimeError):
                pg_raw.close()
        if sq_conn is not None:
            with suppress(sqlite3.Error, OSError):
                sq_conn.close()


# ---------------------------------------------------------------------------
# CLI entrypoint
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=(
            "One-time ProofMesh SQLite -> PostgreSQL historical data migration "
            "and full-table SHA-256 verification tool."
        )
    )
    parser.add_argument(
        "--sqlite",
        type=Path,
        required=True,
        help="Path to the source SQLite database file (opened read-only).",
    )
    parser.add_argument(
        "--database-url",
        default=None,
        help=(
            f"Target PostgreSQL DSN (defaults to ${DEFAULT_DATABASE_ENV} or $DATABASE_URL). "
            "Optional in --dry-run mode."
        ),
    )
    parser.add_argument(
        "--schema",
        default=None,
        help="Target PostgreSQL schema name (defaults to $PROOFMESH_DB_SCHEMA or current schema).",
    )
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument(
        "--dry-run",
        action="store_true",
        help="Inspect SQLite integrity, schema diff, and row counts without mutating PostgreSQL.",
    )
    mode_group.add_argument(
        "--verify-only",
        action="store_true",
        help="Verify row counts, canonical SHA-256 checksums, sequences, and schema_migrations without writing.",
    )
    parser.add_argument(
        "--truncate",
        action="store_true",
        help="Explicitly allow truncating non-empty target PostgreSQL data tables before migration.",
    )
    parser.add_argument(
        "--batch-size",
        type=int,
        default=500,
        help="Batch size for streaming reads and bulk inserts (default: 500).",
    )
    parser.add_argument(
        "--legacy-state-dir",
        type=Path,
        default=None,
        help=(
            "Optional directory containing legacy Goldbach JSON sidecars "
            "(*.goldbach-pool.json / *.goldbach-policy.json) compatible with import_legacy_settings."
        ),
    )
    parser.add_argument(
        "--json-report",
        type=Path,
        default=None,
        help="Optional path to write a structured JSON report (with redacted DSN).",
    )
    return parser


def _write_json_report(path: Path, report: dict[str, Any]) -> None:
    target = path.expanduser()
    target.parent.mkdir(parents=True, exist_ok=True)
    payload = json.dumps(report, indent=2, ensure_ascii=False, sort_keys=True) + "\n"
    target.write_text(payload, encoding="utf-8", newline="\n")


def _print_summary(report: dict[str, Any], *, stream=None) -> None:
    out = sys.stdout if stream is None else stream
    status = report["status"].upper()
    mode = report["mode"]
    dsn = report.get("database_url") or "(offline)"
    schema = report.get("schema") or "public"
    print(
        f"[{status}] mode={mode} sqlite={report['sqlite_path']} "
        f"target={dsn} schema={schema} duration={report['duration_seconds']:.3f}s",
        file=out,
    )
    diff = report.get("schema_diff")
    if diff:
        print(
            f"  tables: migrated={len(diff['migrated_tables'])} "
            f"missing_in_sqlite={len(diff['missing_in_sqlite'])} "
            f"extra_in_sqlite={len(diff['extra_in_sqlite'])}",
            file=out,
        )
    mig = report.get("migration")
    if mig:
        print(
            f"  copied: {mig['total_rows_copied']} rows across "
            f"{len(mig['tables'])} tables; sequences_reset={len(mig['sequences_reset'])}",
            file=out,
        )
    remaps = report.get("legacy_remaps")
    if remaps:
        print(f"  legacy_remaps: {remaps}", file=out)
    ver = report.get("verification")
    if ver:
        failed_tables = [
            t for t, info in ver["tables"].items() if not info["ok"]
        ]
        failed_seqs = [
            s for s, info in ver["sequences"].items() if not info["ok"]
        ]
        print(
            f"  verification: ok={ver['ok']} tables={len(ver['tables'])} "
            f"(failed={len(failed_tables)}) sequences={len(ver['sequences'])} "
            f"(failed={len(failed_seqs)}) schema_migrations_ok={ver['schema_migrations']['ok']}",
            file=out,
        )
        for t in failed_tables:
            info = ver["tables"][t]
            print(
                f"    MISMATCH table={t} sqlite_count={info['sqlite_count']} "
                f"pg_count={info['pg_count']} sqlite_sha={info['sqlite_sha256'][:16]} "
                f"pg_sha={info['pg_sha256'][:16]}",
                file=out,
            )
        for s in failed_seqs:
            info = ver["sequences"][s]
            print(
                f"    SEQUENCE_ERROR {s}: max={info['max_value']} "
                f"last_value={info['last_value']} is_called={info['is_called']}",
                file=out,
            )
    for err in report.get("errors", []):
        print(f"  ERROR: {err}", file=sys.stderr)


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        exit_code, report = run_migration(
            sqlite_path=args.sqlite,
            database_url=args.database_url,
            schema=args.schema,
            dry_run=args.dry_run,
            verify_only=args.verify_only,
            truncate=args.truncate,
            batch_size=args.batch_size,
            legacy_state_dir=args.legacy_state_dir,
        )
    except MigrationError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2

    if args.json_report is not None:
        _write_json_report(args.json_report, report)
    _print_summary(report)
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
