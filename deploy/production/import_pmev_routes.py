"""Build a new offline ledger from a stopped copy and verified ownership CSV."""

from __future__ import annotations

import argparse
import csv
import os
import pathlib
import sqlite3
import tempfile
import time
from contextlib import closing
from typing import TextIO

from pmev_gray_router import RouteStore

BACKENDS = {"primary", "beta_lean", "beta_dag"}


def import_history(conn: sqlite3.Connection, manifest: TextIO) -> tuple[int, int]:
    rows = csv.reader(manifest, strict=True)
    if next(rows, None) != ["request_id", "backend"]:
        raise ValueError("expected request_id,backend header")
    count = inserted = 0
    with conn:
        conn.execute("BEGIN IMMEDIATE")
        if conn.execute(
            """SELECT 1 FROM beta_routes WHERE backend NOT IN (?, ?, ?, 'beta')
               OR phase IN ('probing', 'probe_failed') LIMIT 1""",
            tuple(sorted(BACKENDS)),
        ).fetchone():
            raise ValueError("reconcile unknown owners and unfinished probes before importing")
        for row in rows:
            count += 1
            if len(row) != 2:
                raise ValueError(f"invalid owner row at line {rows.line_num}")
            request_id, backend = row
            if not request_id or request_id.strip() != request_id or backend not in BACKENDS:
                raise ValueError(f"invalid route at line {rows.line_num}")
            prior = conn.execute(
                "SELECT backend, phase FROM beta_routes WHERE request_id=?", (request_id,)
            ).fetchone()
            if prior:
                owner = "beta_lean" if prior[0] == "beta" else prior[0]
                if owner != backend or prior[1] not in ("accepted", "pending"):
                    raise ValueError(f"conflicting route at line {rows.line_num}")
                continue
            conn.execute(
                "INSERT INTO beta_routes(request_id,backend,created_at) VALUES (?,?,?)",
                (request_id, backend, time.time()),
            )
            inserted += 1
        if not count:
            raise ValueError("no verified owners supplied")
    return count, inserted


def rebuild(
    source: pathlib.Path, manifest: TextIO, output: pathlib.Path
) -> tuple[int, int]:
    # Publish only a consistent image. Refuse to overwrite any prior ledger
    # or to attach the image to another database's abandoned sidecars.
    if any(os.path.lexists(str(output) + suffix) for suffix in ("", "-wal", "-shm", "-journal")):
        raise FileExistsError("output path or its SQLite sidecars already exist")
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        path = pathlib.Path(tmp) / "routes.sqlite"
        uri = source.resolve(strict=True).as_uri() + "?mode=ro"
        with closing(sqlite3.connect(uri, uri=True)) as src, closing(sqlite3.connect(path)) as db:
            src.execute("SELECT request_id, created_at FROM beta_routes LIMIT 0")
            src.backup(db)
        RouteStore(str(path)).close()
        with closing(sqlite3.connect(path)) as db:
            counts = import_history(db, manifest)
            if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                raise ValueError("database check failed")
            if db.execute("PRAGMA journal_mode=DELETE").fetchone() != ("delete",):
                raise ValueError("checkpoint failed")
        path.chmod(0o600)
        os.link(path, output)
        return counts


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=pathlib.Path)
    parser.add_argument("manifest", type=pathlib.Path)
    parser.add_argument("output", type=pathlib.Path)
    args = parser.parse_args()
    with args.manifest.open(encoding="utf-8-sig", newline="") as history:
        checked, inserted = rebuild(args.source, history, args.output)
    print(f"Checked {checked} verified rows, added {inserted} query-only routes.")


if __name__ == "__main__":
    main()
