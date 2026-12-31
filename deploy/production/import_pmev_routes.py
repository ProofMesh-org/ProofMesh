"""Build a new offline ledger from a stopped copy and verified ownership CSV."""

from __future__ import annotations

import argparse
import csv
import os
import pathlib
import re
import sqlite3
import sys
import tempfile
import time
from contextlib import closing
from typing import TextIO

from pmev_gray_router import Route, RouteStore, Target

BACKENDS = {"primary", "beta_lean", "beta_dag"}
HEADER = ["request_id", "backend", "origin", "center_id"]
ROUTE_COLUMNS = "backend, binding, phase, origin, center_id, generation, pool_id, envelope, lane"


def _valid_id(value: object) -> bool:
    return isinstance(value, str) and bool(value) and value.strip() == value


def _validate_ledger(conn: sqlite3.Connection, quarantine_legacy_probes: bool) -> None:
    # Check even the IDs omitted from this manifest. A probe is not evidence
    # of acceptance, and an ownership CSV cannot establish that it is safe to release.
    query = f"SELECT request_id, {ROUTE_COLUMNS} FROM beta_routes"
    try:
        with closing(conn.execute(query)) as rows:
            for request_id, *fields in rows:
                if not _valid_id(request_id):
                    raise ValueError("invalid existing route ID")
                route = Route.from_row(*fields)
                if route.phase in ("probing", "probe_failed") and (
                    not quarantine_legacy_probes or route.generation is not None
                ):
                    raise ValueError("reconcile unfinished probes before importing")
    except sqlite3.DatabaseError:
        # SQLite decoding errors may contain the invalid field value.
        raise ValueError("invalid existing route") from None


def import_history(
    conn: sqlite3.Connection, manifest: TextIO, *, quarantine_legacy_probes: bool = False
) -> tuple[int, int]:
    rows = csv.reader(manifest, strict=True)
    header = next(rows, None)
    if header not in (HEADER, HEADER[:2]):
        raise ValueError("expected request_id,backend,origin,center_id or request_id,backend")
    count = inserted = 0
    with conn:
        conn.execute("BEGIN IMMEDIATE")
        _validate_ledger(conn, quarantine_legacy_probes)
        for row in rows:
            count += 1
            if len(row) != len(header):
                raise ValueError(f"invalid owner row at line {rows.line_num}")
            request_id, backend = row[:2]
            if not _valid_id(request_id) or backend not in BACKENDS:
                raise ValueError(f"invalid route at line {rows.line_num}")
            origin = center_id = None
            if header == HEADER:
                try:
                    target = Target(backend, row[2], row[3])
                except (TypeError, ValueError):
                    raise ValueError(f"invalid route at line {rows.line_num}") from None
                origin, center_id = target.origin, target.center_id
            prior = conn.execute(
                f"SELECT {ROUTE_COLUMNS} FROM beta_routes WHERE request_id=?", (request_id,)
            ).fetchone()
            if prior:
                owner = Route.from_row(*prior)
                if owner.phase in ("probing", "probe_failed"):
                    raise ValueError(f"unfinished probe at line {rows.line_num}")
                retryable = (
                    owner.phase in ("retryable", "retryable_sync")
                    and owner.backend == "primary"
                    and re.fullmatch(r"[0-9a-f]{64}", owner.binding or "") is not None
                )
                if (
                    owner.backend != backend
                    or (owner.phase not in ("accepted", "pending") and not retryable)
                    or (origin is not None and owner.origin not in (None, origin))
                    or (center_id is not None and owner.center_id not in (None, center_id))
                ):
                    raise ValueError(f"conflicting route at line {rows.line_num}")
                if origin is not None and (owner.origin is None or owner.center_id is None):
                    result = conn.execute(
                        """UPDATE beta_routes SET origin=COALESCE(origin, ?),
                           center_id=COALESCE(center_id, ?) WHERE request_id=? AND phase=?
                           AND (origin IS NULL OR center_id IS NULL)""",
                        (origin, center_id, request_id, owner.phase),
                    )
                    if result.rowcount != 1:
                        raise ValueError(f"conflicting route at line {rows.line_num}")
                continue
            result = conn.execute(
                """INSERT INTO beta_routes
                   (request_id, backend, created_at, origin, center_id, phase, binding,
                    generation, probe_started_at)
                   VALUES (?, ?, ?, ?, ?, 'pending', NULL, NULL, NULL)""",
                (request_id, backend, time.time(), origin, center_id),
            )
            if result.rowcount != 1:
                raise ValueError(f"failed to reserve route at line {rows.line_num}")
            inserted += 1
        if not count:
            raise ValueError("no verified owners supplied")
    return count, inserted


def _check_output(output: pathlib.Path) -> None:
    # Publish only a consistent image. Refuse to overwrite any prior ledger
    # or to attach the image to another database's abandoned sidecars.
    if any(os.path.lexists(str(output) + suffix) for suffix in ("", "-wal", "-shm", "-journal")):
        raise FileExistsError("output path or its SQLite sidecars already exist")


def rebuild(
    source: pathlib.Path, manifest: TextIO, output: pathlib.Path,
    *, quarantine_legacy_probes: bool = False,
) -> tuple[int, int]:
    _check_output(output)
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        path = pathlib.Path(tmp) / "routes.sqlite"
        uri = source.resolve(strict=True).as_uri() + "?mode=ro"
        with closing(sqlite3.connect(uri, uri=True)) as src, closing(sqlite3.connect(path)) as db:
            src.execute("SELECT request_id, created_at FROM beta_routes LIMIT 0")
            src.backup(db)
        RouteStore(str(path)).close()
        with closing(sqlite3.connect(path)) as db:
            counts = import_history(db, manifest, quarantine_legacy_probes=quarantine_legacy_probes)
            quarantined, probes = db.execute(
                """SELECT count(CASE WHEN origin IS NULL OR center_id IS NULL THEN 1 END),
                          count(CASE WHEN phase IN ('probing', 'probe_failed') THEN 1 END)
                   FROM beta_routes"""
            ).fetchone()
            if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                raise ValueError("database check failed")
            if db.execute("PRAGMA journal_mode=DELETE").fetchone() != ("delete",):
                raise ValueError("checkpoint failed")
        path.chmod(0o600)
        _check_output(output)
        os.link(path, output)
        if quarantined:
            print(f"Quarantined {quarantined} routes with incomplete ownership.", file=sys.stderr)
        if probes:
            print(f"Preserved {probes} quarantined legacy probes.", file=sys.stderr)
        return counts


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument(
        "manifest", type=pathlib.Path,
        help="UTF-8 request_id,backend,origin,center_id CSV. Legacy request_id,backend "
             "rows only reserve or verify IDs and cannot supply missing ownership.",
    )
    parser.add_argument("output", type=pathlib.Path)
    parser.add_argument(
        "--quarantine-legacy-probes", action="store_true",
        help="Preserve unresolved probes without a generation unchanged and isolated. "
             "They must be absent from the CSV.",
    )
    args = parser.parse_args()
    try:
        with args.manifest.open(encoding="utf-8-sig", newline="") as history:
            checked, inserted = rebuild(
                args.source, history, args.output,
                quarantine_legacy_probes=args.quarantine_legacy_probes,
            )
    except (csv.Error, UnicodeError):
        parser.error("invalid UTF-8 CSV")
    except sqlite3.Error:
        parser.error("invalid or unreadable route ledger")
    except (ValueError, FileExistsError) as exc:
        parser.error(str(exc))
    print(f"Checked {checked} verified rows, added {inserted} query-only routes.")


if __name__ == "__main__":
    main()
