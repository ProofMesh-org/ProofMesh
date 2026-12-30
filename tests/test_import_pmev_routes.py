"""Verify imports on isolated stopped SQLite copies."""

import csv
import pathlib
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "deploy/production/import_pmev_routes.py"


class ImportRoutes(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = pathlib.Path(tmp.name)
        self.source = self.root / "old ledger.sqlite"
        self.output = self.root / "new.sqlite"
        with closing(sqlite3.connect(self.source)) as db:
            db.execute("CREATE TABLE beta_routes(request_id TEXT PRIMARY KEY,created_at REAL)")
            db.execute("INSERT INTO beta_routes VALUES ('legacy',1)")
            db.commit()

    def run_import(self, rows, success):
        with (self.root / "owners.csv").open("w", encoding="utf-8-sig", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(["request_id", "backend"])
            writer.writerows(rows)
        old = self.source.read_bytes()
        result = subprocess.run(
            [sys.executable, "-B", SCRIPT, self.source, stream.name, self.output],
            capture_output=True, timeout=10,
        )
        self.assertEqual(old, self.source.read_bytes())
        self.assertEqual(result.returncode == 0, success, result.stderr)

    def test_keeps_existing_and_adds_only_queryable_history(self):
        self.run_import([
            ("legacy", "beta_lean"), ("a", "primary"), ("a", "primary"), ("b", "beta_dag"),
        ], True)
        with closing(sqlite3.connect(self.output)) as db:
            self.assertEqual(
                db.execute("SELECT request_id,backend,binding,phase FROM beta_routes "
                           "ORDER BY request_id").fetchall(),
                [("a", "primary", None, "pending"), ("b", "beta_dag", None, "pending"),
                 ("legacy", "beta_lean", None, "pending")],
            )

    def test_failed_import_never_publishes_partial_output(self):
        for bad in [("legacy", "primary"), ("a", "beta_lean"), ("x", "guess"), ("", "primary")]:
            with self.subTest(row=bad):
                self.run_import([("a", "primary"), bad], False)
                self.assertFalse(self.output.exists())
        self.run_import([], False)
        self.assertFalse(self.output.exists())

    def test_refuses_existing_output_and_stale_wal(self):
        for suffix in ("-wal", ""):
            stale = pathlib.Path(str(self.output) + suffix)
            stale.write_bytes(b"keep")
            self.run_import([("a", "primary")], False)
            self.assertEqual(stale.read_bytes(), b"keep")
            stale.unlink()


if __name__ == "__main__":
    unittest.main()
