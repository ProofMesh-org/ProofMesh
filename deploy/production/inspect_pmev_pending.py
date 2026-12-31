"""List active Host jobs and recorded routes. Does not check authorization or settle jobs."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sqlite3
from collections.abc import Mapping
from contextlib import closing
from pathlib import Path

from pmev_gray_router import Route, _json_object


# Match the in-flight predicates in mcp_jobs/reservation.rs, including formal
# jobs and older leases. Never borrow attempt counts from a replacement lease.
MCP = """
    SELECT j.job_id, j.operation, j.status, j.created_at AS created_epoch,
           j.verifier_request_id, j.verifier_request_json, j.verifier_channel,
           j.lease_epoch, n.node_id IS NOT NULL AS same_lease,
           n.verify_attempts_used, n.max_verify_attempts,
           j.verifier_channel = 'pmev' AND
             COALESCE((j.payload_meta->>'is_large_job')::boolean, FALSE) AS member_large,
           j.verifier_channel = 'pmev' AND
             COALESCE((j.payload_meta->>'is_multifile')::boolean, FALSE) AS global_dag
      FROM external_verification_jobs j
      LEFT JOIN nodes n ON n.node_id = j.node_id AND n.lease_epoch = j.lease_epoch
     WHERE j.pending
"""
V4 = """
    SELECT project_id, delivery_id, dispatch_state AS status,
           EXTRACT(EPOCH FROM created_at)::float8 AS created_epoch,
           verifier_request_id, verifier_request_json
      FROM pm_delivery_verifications
     WHERE dispatch_state IN ('pending_dispatch', 'dispatched')
"""


def schema_from_env(env: Mapping[str, str]) -> str | None:
    """Match pm-host/config/pg.rs and PgPoolConfig's identifier validation."""
    current = env.get("PROOFMESH_RUST_PG_SCHEMA", "").strip()
    legacy = env.get("PROOFMESH_DB_SCHEMA", "").strip()
    if current and legacy and current != legacy:
        raise ValueError("conflicting PostgreSQL schema settings")
    schema = current or legacy
    if schema and not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,62}", schema):
        raise ValueError("invalid PostgreSQL schema identifier")
    return schema or None


def _lookup_sql(db: sqlite3.Connection) -> str:
    # Mirror the legacy column defaults without opening a migrating RouteStore.
    columns = {row[1] for row in db.execute("PRAGMA table_info(beta_routes)")}
    if "request_id" not in columns:
        raise ValueError("missing route ledger")
    defaults = {"backend": "'beta_lean'", "phase": "'pending'"}
    fields = ("backend", "binding", "phase", "origin", "center_id", "generation")
    select = ", ".join(k if k in columns else defaults.get(k, "NULL") for k in fields)
    return f"SELECT {select} FROM beta_routes WHERE request_id = ? COLLATE BINARY LIMIT 2"


def _request_id(raw: str | None) -> str | None:
    # Match pm-service's VerifierRequestEnvelope, including deny_unknown_fields.
    if not isinstance(raw, str):
        return None
    try:
        fields = _json_object(raw.encode("utf-8"))
        for key, bits in (("schema_version", 8), ("work_version", 64)):
            value = fields.pop(key, None)
            if type(value) is not int or not 0 <= value < 2**bits:
                return None
        if fields.keys() != {
            "request_id", "project_id", "bench_id", "manifest_version", "work_id",
            "delivery_id", "capability", "environment_id", "content_sha256",
        }:
            return None
        for value in fields.values():
            if not isinstance(value, str):
                return None
            value.encode("utf-8")  # Python's JSON decoder accepts escaped lone surrogates.
    except (ValueError, RecursionError):
        return None
    rid = fields["request_id"]
    if not re.fullmatch(r"[0-9A-Za-z:_.-]{1,128}", rid) or rid.startswith("pending-"):
        return None
    return rid


def _review(row: dict, db: sqlite3.Connection, lookup: str) -> str | None:
    saved_id = row.pop("verifier_request_id")
    envelope = row.pop("verifier_request_json")
    row.update(
        request_id=None, ack=None, backend=None, phase=None, origin_sha256=None, center_id=None,
    )
    v4 = "delivery_id" in row
    # A V4 send can lose its ACK before the Host records the request ID.
    if v4 and (not isinstance(saved_id, str) or not saved_id.strip()):
        return "missing_request_id"
    rid = _request_id(envelope)
    if rid is None:
        return "invalid_envelope"
    row["request_id"] = rid
    if not v4 and isinstance(saved_id, str) and saved_id.startswith("pending-"):
        row["ack"] = False
    elif saved_id == rid and (not v4 or row["status"] == "dispatched"):
        row["ack"] = True
    else:
        return "ack_mismatch"

    try:
        records = db.execute(lookup, (rid,)).fetchall()
    except UnicodeDecodeError:
        return "invalid_route"
    if not records:
        return "missing_route"
    if len(records) != 1:
        return "invalid_route"
    try:
        owner = Route.from_row(*records[0])
    except sqlite3.DatabaseError:
        return "invalid_route"
    row.update(backend=owner.backend, phase=owner.phase, center_id=owner.center_id)
    if owner.origin:
        row["origin_sha256"] = hashlib.sha256(owner.origin.encode()).hexdigest()
    if owner.phase in ("probing", "probe_failed"):
        return "probe"
    if not owner.origin or not owner.center_id:
        return "missing_owner"
    if v4:
        allowed = ("primary",)
    elif row["verifier_channel"] == "pmev":
        allowed = ("beta_dag",) if row["global_dag"] else ("beta_lean",)
    else:
        allowed = ("primary", "beta_lean") if row["operation"] == "verify_draft" else ("primary",)
    if owner.backend not in allowed or owner.phase in ("retryable", "retryable_sync"):
        return "invalid_route"
    if row["ack"] and owner.phase == "unsent":
        return "invalid_route"
    return None


def inspect_pending(
    pg, ledger: Path, limit: int = 100, offset: int = 0, *, schema: str | None = None,
) -> dict:
    """Use a fresh psycopg dict_row connection. The two snapshots are independent."""
    if not 1 <= limit <= 1000 or offset < 0:
        raise ValueError("invalid page")
    pg.execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
    if schema is not None:
        # Never fall back to unrelated public tables if the configured schema is incomplete.
        selected = pg.execute(
            """SELECT pg_catalog.set_config('search_path', pg_catalog.quote_ident(nspname), true)
                 FROM pg_catalog.pg_namespace
                WHERE nspname = %s AND pg_catalog.has_schema_privilege(oid, 'USAGE')""",
            (schema,),
        ).fetchone()
        if selected is None:
            raise ValueError("configured PostgreSQL schema unavailable")
    snapshot = pg.execute("SELECT EXTRACT(EPOCH FROM now())::float8 AS snapshot_epoch")
    now = snapshot.fetchone()["snapshot_epoch"]

    def age(created: float) -> int:
        return max(0, int(now - created))

    def page(query: str, order: str) -> dict:
        stats = pg.execute(
            f"SELECT count(*) AS total, min(created_epoch) AS oldest_epoch FROM ({query}) active"
        ).fetchone()
        rows = pg.execute(
            f"{query} ORDER BY created_epoch, {order} LIMIT %s OFFSET %s", (limit, offset)
        ).fetchall()
        for row in rows:
            row["age_seconds"] = age(row["created_epoch"])
            row["issue"] = _review(row, db, lookup)
        oldest = stats["oldest_epoch"]
        return {
            "total": stats["total"],
            "oldest_age_seconds": age(oldest) if oldest is not None else None,
            "rows": rows,
        }

    uri = ledger.resolve(strict=True).as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        # Distinguish a malformed UTF-8 row from an actual database read failure.
        db.text_factory = bytes.decode
        db.execute("BEGIN")
        lookup = _lookup_sql(db)
        return {
            "snapshot_epoch": now, "limit": limit, "offset": offset,
            "authorization_checked": False,
            "mcp": page(MCP, "job_id"),
            "v4": page(V4, "project_id, delivery_id"),
        }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ledger", type=Path, required=True)
    parser.add_argument("--limit", type=int, default=100, help="rows per group (1-1000)")
    parser.add_argument("--offset", type=int, default=0, help="rows to skip per group")
    args = parser.parse_args()
    if not 1 <= args.limit <= 1000 or args.offset < 0:
        parser.error("require 1 <= limit <= 1000 and offset >= 0")
    dsn = os.environ.get("PROOFMESH_DATABASE_URL", "").strip()
    if not dsn:
        parser.error("set PROOFMESH_DATABASE_URL")
    try:
        schema = schema_from_env(os.environ)
    except ValueError as exc:
        parser.error(str(exc))
    try:
        import psycopg
        from psycopg.rows import dict_row
    except ImportError:
        parser.error("install psycopg 3")

    try:
        with psycopg.connect(dsn, row_factory=dict_row, connect_timeout=10) as pg:
            report = inspect_pending(pg, args.ledger, args.limit, args.offset, schema=schema)
        print(json.dumps(report, allow_nan=False))
    except (psycopg.Error, sqlite3.Error, OSError, ValueError, OverflowError):
        # Database diagnostics can include the DSN or raw row contents.
        parser.exit(1, "Unable to read pending jobs. Check the Host database, schema and route ledger.\n")


if __name__ == "__main__":
    main()
