"""List pending Host jobs, follow-ups and draft slots without checking authorization or settling jobs."""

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

from pmev_gray_router import Route, _envelope_hash, _json_object, _valid_pool_id


# Match the in-flight predicates in mcp_jobs/reservation.rs, including formal
# jobs and older leases. Never borrow attempt counts from a replacement lease.
MCP = """
    SELECT j.job_id, j.operation, j.status, j.created_at AS created_epoch,
           j.verifier_request_id, j.verifier_request_json, {channel} AS verifier_channel,
           j.lease_epoch, n.node_id IS NOT NULL AS same_lease,
           n.verify_attempts_used, n.max_verify_attempts,
           {large} AS member_large, {dag} AS global_dag,
           {tracked} AS router_notifications, {center} AS frozen_center,
           {since} AS unconfirmed_since, {probes} AS unconfirmed_probes,
           {released} AS quota_released, {locked} AS verifying_this_job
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
# Retired executions outlive the business row. Neither a future retry nor a
# missing schedule proves that a trace or a notification has completed.
FOLLOWUP = """
    SELECT f.job_id, f.operation, f.acknowledged, f.refunded, f.late, f.status,
           f.attempts, f.next_attempt_at, f.request_json AS verifier_request_json,
           j.job_id IS NOT NULL AS job_present, j.created_at AS created_epoch,
           {channel} AS verifier_channel, {center} AS frozen_center,
           CASE WHEN j.job_id IS NOT NULL THEN {dag} END AS global_dag
      FROM external_verifier_followup f
      LEFT JOIN external_verification_jobs j ON j.job_id = f.job_id
     WHERE f.status IS NULL OR f.next_attempt_at IS NOT NULL
        OR (f.operation = 'verify_draft' AND f.status IN ('passed', 'failed', 'error')
            AND f.notified_at IS NULL)
"""
FOLLOWUP_FIELDS = {
    "job_id", "operation", "acknowledged", "refunded", "late", "status",
    "attempts", "next_attempt_at", "request_json", "notified_at",
}
ROUTE_FIELDS = (
    "backend", "binding", "phase", "origin", "center_id", "generation",
    "pool_id", "envelope", "lane", "uncertain", "terminal",
)
SLOT_FIELDS = {"request_id", "created_at", "backend", "phase", "lane", "pool_id", "terminal"}
# Match both concurrency checks in pmev_rollout.py, independently of active
# Host rows. A baseline route can have a pool ID but still uses the primary.
OPEN_SLOTS = """
    FROM beta_routes
    WHERE terminal IS NULL AND phase IN ('pending', 'accepted')
      AND ((backend = 'primary' AND lane IN ('draft', 'baseline')) OR lane = 'auto')
"""
# A damaged SQLite timestamp is neither an age nor safe to echo verbatim.
SLOT_TIME = "CASE WHEN typeof(created_at) IN ('real', 'integer') THEN created_at END"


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


def _pg_queries(pg, missing: list[str]) -> tuple[str, str | None]:
    # Use pg_catalog, not information_schema: the latter hides inaccessible
    # tables, making a permission error look like an uninstalled migration.
    def columns(table: str, wanted: set[str]) -> set[str]:
        records = pg.execute(
            """SELECT attname, pg_catalog.has_column_privilege(attrelid, attnum, 'SELECT') AS readable
                 FROM pg_catalog.pg_attribute
                WHERE attrelid = pg_catalog.to_regclass(%s) AND attnum > 0 AND NOT attisdropped""",
            (table,),
        ).fetchall()
        if any(not r["readable"] for r in records if r["attname"] in wanted):
            raise ValueError("missing PostgreSQL column permission")
        present = {r["attname"] for r in records}
        missing.extend(f"{table}.{name}" for name in wanted - present)
        return present

    jobs = columns("external_verification_jobs", {
        "verifier_channel", "payload_meta", "payload_json", "unconfirmed_since",
        "unconfirmed_probes", "quota_released_at",
    })
    nodes = columns("nodes", {"verifying_job_id"})
    follow = columns("external_verifier_followup", FOLLOWUP_FIELDS)

    # Only substitute fixed projections. Missing optional fields must not
    # imply a default verifier channel, a refund, or an unlocked node.
    def inflight(flag: str) -> str:
        if not {"verifier_channel", "payload_meta"} <= jobs:
            return "NULL"
        return ("j.verifier_channel = 'pmev' AND "
                f"COALESCE((j.payload_meta->>'{flag}')::boolean, FALSE)")

    def frozen_center(request: str) -> str:
        # Host stores this pin in text JSON, separately from the envelope.
        # Validate before casting and project only a string, never the proof.
        if "payload_json" not in jobs:
            return "NULL"
        return f"""
            CASE WHEN j.operation = 'submit_proof'
                       AND pg_catalog.strpos({request}, 'pmformal-') > 0
                       AND pg_catalog.pg_input_is_valid(j.payload_json, 'jsonb')
                 THEN CASE WHEN pg_catalog.jsonb_typeof(
                      j.payload_json::jsonb->'formal_compute'->'center_id') = 'string'
                      THEN j.payload_json::jsonb->'formal_compute'->>'center_id' END
            END"""

    channel = "j.verifier_channel" if "verifier_channel" in jobs else "NULL"
    dag = inflight("is_multifile")
    mcp = MCP.format(
        channel=channel, large=inflight("is_large_job"), dag=dag,
        center=frozen_center("j.verifier_request_json"),
        tracked=("COALESCE(j.payload_meta->'router_notifications' = 'true'::jsonb, FALSE)"
                 if "payload_meta" in jobs else "NULL"),
        since="j.unconfirmed_since" if "unconfirmed_since" in jobs else "NULL",
        probes="j.unconfirmed_probes" if "unconfirmed_probes" in jobs else "NULL",
        released="j.quota_released_at IS NOT NULL" if "quota_released_at" in jobs else "NULL",
        locked=("CASE WHEN n.node_id IS NOT NULL THEN COALESCE(n.verifying_job_id = j.job_id, FALSE) END"
                if "verifying_job_id" in nodes else "NULL"),
    )
    if not FOLLOWUP_FIELDS <= follow:
        return mcp, None
    return mcp, FOLLOWUP.format(channel=channel, dag=dag, center=frozen_center("f.request_json"))


def _route_fields(columns: set[str]) -> str:
    # Mirror legacy column defaults without opening a migrating RouteStore.
    if "request_id" not in columns:
        raise ValueError("missing route ledger")
    defaults = {"backend": "'beta_lean'", "phase": "'pending'"}
    return ", ".join(k if k in columns else defaults.get(k, "NULL") for k in ROUTE_FIELDS)


def _envelope(raw: str | None) -> dict | None:
    # Match pm-service's VerifierRequestEnvelope, including deny_unknown_fields.
    if not isinstance(raw, str):
        return None
    try:
        fields = _json_object(raw.encode("utf-8"))
        for key, bits in (("schema_version", 8), ("work_version", 64)):
            value = fields.get(key)
            if type(value) is not int or not 0 <= value < 2**bits:
                return None
        if fields.keys() != {
            "schema_version", "work_version",
            "request_id", "project_id", "bench_id", "manifest_version", "work_id",
            "delivery_id", "capability", "environment_id", "content_sha256",
        }:
            return None
        for key, value in fields.items():
            if key in ("schema_version", "work_version"):
                continue
            if not isinstance(value, str):
                return None
            value.encode("utf-8")  # Python's JSON decoder accepts escaped lone surrogates.
    except (ValueError, RecursionError):
        return None
    rid = fields["request_id"]
    if not re.fullmatch(r"[0-9A-Za-z:_.-]{1,128}", rid) or rid.startswith("pending-"):
        return None
    return fields  # Keep both version fields for the router digest.


def _review_route(row: dict, record: tuple, envelope: dict | None = None) -> str | None:
    uncertain, terminal = record[9:]
    if record[7] is None:
        row["warnings"].append("missing_envelope_digest")
    try:
        owner = Route.from_row(*record[:9])
    except sqlite3.DatabaseError:
        return "invalid_route"
    row.update(backend=owner.backend, phase=owner.phase, center_id=owner.center_id,
               pool_id=owner.pool_id or None, lane=owner.lane)
    if owner.origin:
        row["origin_sha256"] = hashlib.sha256(owner.origin.encode()).hexdigest()
    if owner.envelope is not None and envelope is not None:
        row["envelope_matches"] = owner.envelope == _envelope_hash(envelope)
    if uncertain not in (None, 0, 1):
        return "invalid_route"
    if terminal is not None and not (
        isinstance(terminal, str)
        and re.fullmatch(r"(?:late-)?(?:passed|failed|error)(?:-refunded)?", terminal)
    ):
        return "invalid_route"
    row.update(terminal=terminal, uncertain=bool(uncertain) if uncertain is not None else None)
    if terminal is not None and row.get("kind") == "notify":
        expected = ("late-" if row["late"] else "") + row["status"]
        if row["refunded"]:
            expected += "-refunded"
        row["terminal_matches"] = terminal == expected
    elif terminal is not None:
        row["warnings"].append("unexpected_terminal")

    if row.get("envelope_matches") is False:
        return "envelope_mismatch"
    if row.get("terminal_matches") is False:
        return "terminal_mismatch"
    if owner.phase in ("probing", "probe_failed"):
        return "probe"
    if not owner.origin or not owner.center_id:
        return "missing_owner"
    return None


def _review(row: dict, db: sqlite3.Connection, lookup: str) -> str | None:
    saved_id = row.pop("verifier_request_id", None)
    frozen_center = row.pop("frozen_center", None)
    envelope = _envelope(row.pop("verifier_request_json"))
    row.update(
        request_id=None, ack=None, backend=None, phase=None, origin_sha256=None, center_id=None,
        pool_id=None, lane=None, terminal=None, uncertain=None, envelope_matches=None, warnings=[],
    )
    v4 = "delivery_id" in row
    followup = "acknowledged" in row
    if followup:
        row.update(kind="trace" if row["status"] is None else "notify",
                   ack=row["acknowledged"], terminal_matches=None)
        if not row["job_present"]:
            row["warnings"].append("missing_job")
        if row["next_attempt_at"] is None:
            row["warnings"].append("unscheduled")
        if row["kind"] == "notify" and row["operation"] != "verify_draft":
            row["warnings"].append("unexpected_notification")
        # Unlike the business table, the independent outbox has no job_id
        # format constraint. Never print arbitrary text from a damaged row.
        if not isinstance(row["job_id"], str) or not re.fullmatch(r"vj_[0-9a-f]{32}", row["job_id"]):
            row["job_id"] = None
            return "invalid_job_id"
    # A V4 send can lose its ACK before the Host records the request ID.
    if v4 and (not isinstance(saved_id, str) or not saved_id.strip()):
        return "missing_request_id"
    if envelope is None:
        return "invalid_envelope"
    rid = row["request_id"] = envelope["request_id"]
    pilot = not v4 and rid.startswith("pmformal-")
    if pilot:
        row["formal_center_matches"] = None
    # The proof and draft protocols bind the Host job ID. A replan uses
    # the request ID instead, and V4 encodes its own delivery identifier.
    if (not v4 and row["operation"] in ("submit_proof", "verify_draft")
            and envelope["delivery_id"] != row["job_id"]):
        return "delivery_mismatch"
    if not followup:
        if not v4 and isinstance(saved_id, str) and saved_id.startswith("pending-"):
            row["ack"] = False
        elif saved_id == rid and (not v4 or row["status"] == "dispatched"):
            row["ack"] = True
        else:
            return "ack_mismatch"

    records = db.execute(lookup, (rid,)).fetchall()
    if not records:
        return "missing_route"
    if len(records) != 1:
        return "invalid_route"
    issue = _review_route(row, records[0], envelope)
    if pilot:
        # Neither the envelope hash nor a placeholder for an origin proves
        # that this is the same center the Host pinned at dispatch.
        if (row["center_id"] in (None, "by-origin") or frozen_center == "by-origin"
                or not isinstance(frozen_center, str) or ".." in frozen_center
                or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9:_.-]{0,127}", frozen_center)):
            row["warnings"].append("formal_center_unchecked")
        else:
            row["formal_center_matches"] = frozen_center == row["center_id"]
            if not row["formal_center_matches"]:
                issue = issue or "center_mismatch"
    if issue:
        return issue
    if row["phase"] in ("retryable", "retryable_sync") or row["ack"] and row["phase"] == "unsent":
        return "invalid_route"
    if v4:
        allowed = ("primary",)
    elif pilot:
        allowed = ("beta_lean",)
    elif row["verifier_channel"] is None:
        # Do not infer a default channel from a deleted business row.
        row["warnings"].append("unknown_channel")
        return None
    elif row["verifier_channel"] == "pmev":
        if row["global_dag"] is None:
            row["warnings"].append("unknown_payload_type")
            allowed = ("beta_dag", "beta_lean")
        else:
            allowed = ("beta_dag",) if row["global_dag"] else ("beta_lean",)
    else:
        allowed = ("primary", "beta_lean") if row["operation"] == "verify_draft" else ("primary",)
    return None if row["backend"] in allowed else "invalid_route"


def _uncovered() -> dict:
    return dict(covered=False, total=None, unknown_age_count=None, oldest_age_seconds=None, rows=[])


def _age(now: float, created: float | None) -> int | None:
    return max(0, int(now - created)) if created is not None else None


def _slots(db: sqlite3.Connection, fields: str, now: float, limit: int, offset: int) -> dict:
    stats = db.execute(
        "SELECT lane = 'auto', CASE WHEN lane = 'auto' THEN pool_id END, "
        f"count(*), count(*) - count({SLOT_TIME}), min({SLOT_TIME}) "
        + OPEN_SLOTS + " GROUP BY 1, 2"
    )
    total = unknown = primary = invalid_pool = 0
    pools = {}
    oldest = None
    for auto, pool, count, undated, created in stats:
        total += count
        unknown += undated
        if created is not None and (oldest is None or created < oldest):
            oldest = created
        if not auto:
            primary += count
        elif _valid_pool_id(pool):
            pools[pool] = count
        else:
            invalid_pool += count  # Include damaged auto rows without echoing arbitrary data.

    rows = []
    for rid, created, *record in db.execute(
        f"SELECT request_id, {SLOT_TIME} AS created_epoch, {fields} " + OPEN_SLOTS
        + " ORDER BY created_epoch NULLS LAST, request_id COLLATE BINARY LIMIT ? OFFSET ?",
        (limit, offset),
    ):
        row = dict(request_id=rid, created_epoch=created, age_seconds=_age(now, created),
                   backend=None, phase=None, origin_sha256=None, center_id=None,
                   lane=None, pool_id=None, uncertain=None, warnings=[])
        row["issue"] = _review_route(row, record)
        if not isinstance(rid, str) or not re.fullmatch(r"[0-9A-Za-z:_.-]{1,128}", rid):
            row.update(request_id=None, issue="invalid_route")
        rows.append(row)
    return dict(
        covered=True, total=total, unknown_age_count=unknown, oldest_age_seconds=_age(now, oldest),
        primary_total=primary, auto_by_pool=pools, auto_unknown_pool=invalid_pool, rows=rows,
    )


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

    missing: list[str] = []
    mcp, followup = _pg_queries(pg, missing)

    def page(query: str, order: str) -> dict:
        stats = pg.execute(
            "SELECT count(*) AS total, min(created_epoch) AS oldest_epoch, "
            f"count(*) - count(created_epoch) AS unknown_age_count FROM ({query}) active"
        ).fetchone()
        rows = pg.execute(
            f"{query} ORDER BY created_epoch NULLS LAST, {order} LIMIT %s OFFSET %s", (limit, offset)
        ).fetchall()
        for row in rows:
            row["age_seconds"] = _age(now, row["created_epoch"])
            row["issue"] = _review(row, db, lookup)
        return {
            "covered": True, "total": stats["total"],
            "unknown_age_count": stats["unknown_age_count"],
            "oldest_age_seconds": _age(now, stats["oldest_epoch"]), "rows": rows,
        }

    uri = ledger.resolve(strict=True).as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        # Invalid text must not hide later rows. Only validated route fields
        # are emitted, never the raw ledger values, bindings or digests.
        def decode(raw: bytes) -> str | bytes:
            try:
                return raw.decode()
            except UnicodeDecodeError:
                return raw  # The affected field will fail type validation.

        db.text_factory = decode
        db.execute("BEGIN")
        columns = {r[1] for r in db.execute("PRAGMA table_info(beta_routes)")}
        missing.extend(f"beta_routes.{k}" for k in (set(ROUTE_FIELDS) | SLOT_FIELDS) - columns)
        fields = _route_fields(columns)
        lookup = f"SELECT {fields} FROM beta_routes WHERE request_id = ? COLLATE BINARY LIMIT 2"
        return {
            "snapshot_epoch": now, "limit": limit, "offset": offset,
            "authorization_checked": False, "missing_columns": sorted(missing),
            "mcp": page(mcp, "j.job_id"),
            "v4": page(V4, "project_id, delivery_id"),
            "followup": page(followup, "f.job_id") if followup else _uncovered(),
            "open_slots": (_slots(db, fields, now, limit, offset) if SLOT_FIELDS <= columns
                           else dict(_uncovered(), primary_total=None, auto_by_pool=None,
                                     auto_unknown_pool=None)),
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
