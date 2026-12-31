"""Verify imports on isolated stopped SQLite copies."""

import csv
import io
import json
import pathlib
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from unittest.mock import patch

SCRIPT = pathlib.Path(__file__).resolve().parents[1] / "deploy/production/import_pmev_routes.py"
OWNER_HEADER = ("request_id", "backend", "origin", "center_id")

with patch.object(sys, "path", [str(SCRIPT.parent), *sys.path]):
    import import_pmev_routes as importer
    import pmev_gray_router as router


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

    def run_import(self, rows, success, header=OWNER_HEADER[:2], *options):
        with (self.root / "owners.csv").open("w", encoding="utf-8-sig", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(header)
            writer.writerows(rows)
        old = self.source.read_bytes()
        result = subprocess.run(
            [sys.executable, "-B", SCRIPT, self.source, stream.name, self.output, *options],
            capture_output=True, timeout=10,
        )
        self.assertEqual(old, self.source.read_bytes())
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result

    def test_keeps_existing_and_adds_only_queryable_history(self):
        result = self.run_import([
            ("legacy", "beta_lean"), ("a", "primary"), ("a", "primary"), ("b", "beta_dag"),
        ], True)
        self.assertIn(b"Quarantined 3", result.stderr)
        with closing(sqlite3.connect(self.output)) as db:
            self.assertEqual(db.execute(
                "SELECT count(*) FROM beta_routes WHERE origin IS NULL AND center_id IS NULL"
            ).fetchone(), (3,))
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
        for suffix in ("-wal", "-shm", "-journal", ""):
            stale = pathlib.Path(str(self.output) + suffix)
            stale.write_bytes(b"keep")
            self.run_import([("a", "primary")], False)
            self.assertEqual(stale.read_bytes(), b"keep")
            stale.unlink()

    @staticmethod
    def add_legacy_columns(db):
        db.executescript("""
            ALTER TABLE beta_routes ADD COLUMN backend TEXT DEFAULT 'beta';
            ALTER TABLE beta_routes ADD COLUMN binding TEXT;
            ALTER TABLE beta_routes ADD COLUMN phase TEXT DEFAULT 'pending';
        """)

    def test_old_lost_ack_and_unlisted_routes_never_poll_the_new_center(self):
        path = "/v1/enqueue-lean"
        headers = {"X-ProofMesh-Verifier-Channel": "pmev"}
        payload = b'{"request":{"request_id":"legacy","capability":"lean4:l1-draft"}}'
        # The pre-upgrade router wrote this digest before sending the draft to A.
        binding = "d44949da749948a5f64872d95e0665f6632bc3ada3709d32ec65cefcaa6ccd2f"
        with closing(sqlite3.connect(self.source)) as db:
            self.add_legacy_columns(db)
            # Keep a stopped writer open so the final committed claims are still in the WAL.
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("UPDATE beta_routes SET binding=?", (binding,))
            db.execute("INSERT INTO beta_routes(request_id,created_at) VALUES ('unlisted',2)")
            db.commit()
            result = self.run_import(
                [("legacy", "beta_lean", "https://a.invalid", "a")], True, OWNER_HEADER
            )
            self.assertIn(b"Quarantined 1", result.stderr)

        config = router.RouterConfig(
            db_path=str(self.output), beta_url="https://b.invalid", beta_center_id="b",
            beta_submit_token="test-b",
        )
        with closing(router.RouteStore(config.db_path)) as store, patch.object(
            router, "forward_http"
        ) as forward:
            app = router.PmevGrayRouterApp(config, store)
            old = store.get("legacy")
            self.assertEqual(
                (old.backend, old.binding, old.phase, old.origin, old.center_id),
                ("beta_lean", binding, "pending", "https://a.invalid", "a"),
            )
            forward.return_value = router.UpstreamReply(404, b'{"error":"not_found"}')
            for reply in (
                app.handle("POST", "/v1/status", {}, b'{"request_id":"legacy"}'),
                app.handle("POST", "/v1/status", {}, b'{"request_id":"unlisted"}'),
                app.handle("POST", path, headers, payload),
            ):
                self.assertEqual(reply.status, 503)
                self.assertIs(json.loads(reply.body)["uncommitted"], False)
            changed = b'{"request":{"request_id":"legacy"}}'
            self.assertEqual(app.handle("POST", path, headers, changed).status, 409)
            self.assertEqual(store.get("legacy"), old)
            forward.assert_not_called()
            ack = b'{"request_id":"new","status":"enqueued"}'
            forward.return_value = router.UpstreamReply(200, ack)
            # The old minimal envelope stays pinned to A. The same missing
            # declaration on a new request is rejected before contacting B.
            incomplete = payload.replace(b"legacy", b"missing")
            rejected = app.handle("POST", path, headers, incomplete)
            self.assertEqual(rejected.status, 400)
            self.assertIs(json.loads(rejected.body)["uncommitted"], True)
            forward.assert_not_called()
            fresh = json.dumps({
                "request": {"request_id": "new", "capability": "lean4:l1-draft"},
                "source": "theorem t : True := trivial",
                "signatures": ["theorem t : True"],
            }).encode()
            self.assertEqual(app.handle("POST", path, headers, fresh).status, 200)
            forward.assert_called_once()
            self.assertEqual(forward.call_args.kwargs["url"], "https://b.invalid" + path)

    def test_fill_only_missing_fields_and_rebuild_idempotently(self):
        binding, generation = "a" * 64, "b" * 32
        with closing(sqlite3.connect(self.source)) as db:
            self.add_legacy_columns(db)
            db.executescript("""
                ALTER TABLE beta_routes ADD COLUMN origin TEXT;
                ALTER TABLE beta_routes ADD COLUMN center_id TEXT;
                ALTER TABLE beta_routes ADD COLUMN generation TEXT;
            """)
            db.execute("UPDATE beta_routes SET origin='https://a.invalid',phase='accepted',"
                       "binding=?,generation=?", (binding, generation))
            db.execute(
                "INSERT INTO beta_routes(request_id,created_at,backend,binding,phase,center_id)"
                " VALUES ('retry',2,'primary',?,'retryable_sync','p')", (binding,)
            )
            db.commit()
        manifest = (
            "request_id,backend,origin,center_id\n"
            "legacy,beta_lean,https://A.invalid:443/,a\n"
            "retry,primary,https://p.invalid,p\n"
            "other,beta_lean,https://C.invalid:443/,c\n"
            "other,beta_lean,https://c.invalid,c\n"
        )
        self.assertEqual(importer.rebuild(self.source, io.StringIO(manifest), self.output), (4, 1))
        again = self.root / "again.sqlite"
        self.assertEqual(importer.rebuild(self.output, io.StringIO(manifest), again), (4, 0))
        with closing(sqlite3.connect(self.output)) as db, closing(sqlite3.connect(again)) as copy:
            query = "SELECT * FROM beta_routes ORDER BY request_id"
            self.assertEqual(db.execute(query).fetchall(), copy.execute(query).fetchall())
            self.assertEqual(db.execute(
                "SELECT request_id,backend,origin,center_id,binding,phase,generation,created_at "
                "FROM beta_routes WHERE request_id != 'other' ORDER BY request_id"
            ).fetchall(), [
                ("legacy", "beta", "https://a.invalid", "a", binding, "accepted", generation, 1),
                ("retry", "primary", "https://p.invalid", "p", binding, "retryable_sync", None, 2),
            ])
            self.assertEqual(db.execute(
                "SELECT origin,center_id,binding,phase FROM beta_routes WHERE request_id='other'"
            ).fetchone(), ("https://c.invalid", "c", None, "pending"))

    def test_last_conflict_rolls_back_both_backfill_and_insert(self):
        router.RouteStore(str(self.source)).close()
        with closing(sqlite3.connect(self.source)) as db:
            db.execute("UPDATE beta_routes SET origin='https://a.invalid'")
            db.commit()
            before = db.execute("SELECT * FROM beta_routes").fetchall()
            for conflict in (
                "legacy,beta_lean,https://b.invalid,a",
                "new,primary,https://p.invalid,changed",
            ):
                manifest = io.StringIO(
                    "request_id,backend,origin,center_id\n"
                    "legacy,beta_lean,https://a.invalid,a\n"
                    "new,primary,https://p.invalid,p\n" + conflict + "\n"
                )
                with self.subTest(conflict=conflict):
                    with self.assertRaisesRegex(ValueError, "conflict"):
                        importer.import_history(db, manifest)
                    self.assertFalse(db.in_transaction)
                    self.assertEqual(db.execute("SELECT * FROM beta_routes").fetchall(), before)

    def test_rejects_partial_or_invalid_evidence_without_echoing_secrets(self):
        for fields in [
            ("https://a.invalid",), ("", "a"), ("https://a.invalid", ""),
            ("https://a.invalid", "bad id"), ("https://fake:private@test.invalid", "a"),
        ]:
            with self.subTest(fields=fields):
                result = self.run_import([("legacy", "beta_lean", *fields)], False, OWNER_HEADER)
                self.assertIn(b"invalid", result.stderr)
                self.assertNotIn(b"private", result.stdout + result.stderr)
                self.assertFalse(self.output.exists())

    def test_rejects_unfinished_probes_unknown_phases_and_unbound_retries(self):
        with closing(sqlite3.connect(self.source)) as db:
            self.add_legacy_columns(db)
            for phase, request_id, reason in (
                ("probing", "other", b"unfinished probe"),
                ("probe_failed", "other", b"unfinished probe"),
                ("unknown", "other", b"invalid"),
                (None, "other", b"invalid"),
                ("retryable", "legacy", b"conflict"),
                ("retryable_sync", "legacy", b"conflict"),
            ):
                with self.subTest(phase=phase):
                    db.execute("UPDATE beta_routes SET backend='primary',phase=?", (phase,))
                    db.commit()
                    result = self.run_import(
                        [(request_id, "primary", "https://p.invalid", "p")], False, OWNER_HEADER
                    )
                    self.assertIn(reason, result.stderr)
                    self.assertFalse(self.output.exists())

    def test_explicit_probe_quarantine_only_preserves_unlisted_legacy_probes(self):
        option = "--quarantine-legacy-probes"
        owner = ("primary", "https://p.invalid", "p")
        with closing(sqlite3.connect(self.source)) as db:
            self.add_legacy_columns(db)
            db.execute("UPDATE beta_routes SET backend='primary',phase='probe_failed'")
            db.execute(
                "INSERT INTO beta_routes VALUES ('retry',2,'primary',NULL,'retryable_sync')"
            )
            db.commit()
        result = self.run_import([("legacy", *owner)], False, OWNER_HEADER, option)
        self.assertIn(b"unfinished probe", result.stderr)
        self.assertFalse(self.output.exists())
        result = self.run_import([("other", *owner)], True, OWNER_HEADER, option)
        self.assertIn(b"Preserved 1 quarantined legacy probe", result.stderr)
        with closing(sqlite3.connect(self.output)) as db:
            self.assertEqual(db.execute(
                "SELECT request_id,phase,binding,origin,center_id,generation,created_at "
                "FROM beta_routes WHERE request_id != 'other' ORDER BY request_id"
            ).fetchall(), [
                ("legacy", "probe_failed", None, None, None, None, 1),
                ("retry", "retryable_sync", None, None, None, None, 2),
            ])
        with closing(router.RouteStore(str(self.output))) as store:
            _, claimed = store.begin_status("current", 1, router.Target(*owner))
            self.assertTrue(claimed)
        with closing(sqlite3.connect(self.output)) as db, self.assertRaisesRegex(
            ValueError, "unfinished probe"
        ):
            history = io.StringIO("request_id,backend\nother,primary\n")
            importer.import_history(db, history, quarantine_legacy_probes=True)


if __name__ == "__main__":
    unittest.main()
