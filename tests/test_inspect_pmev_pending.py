"""Exercise the pending report with synthetic Host rows and a real offline ledger."""

import hashlib
import io
import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from unittest.mock import Mock, patch

PRODUCTION = Path(__file__).resolve().parents[1] / "deploy/production"
with patch.object(sys, "path", [str(PRODUCTION), *sys.path]):
    import inspect_pmev_pending as pending

ORIGIN = "https://private-marker.invalid"


def envelope(name, **changes):
    # Mirror pm-service's VerifierRequestEnvelope, not the outer Lean payload.
    return json.dumps(dict(
        schema_version=1, request_id=name, project_id="p", bench_id="lean4",
        manifest_version="1", work_id="node", work_version=1, delivery_id=f"job-{name}",
        capability="lean4:l1-draft", environment_id="private-marker", content_sha256="a" * 64,
    ) | changes)


def job(name, **changes):
    return dict(
        job_id=f"job-{name}", operation="verify_draft", verifier_channel="default",
        status="QUEUED", created_epoch=100, lease_epoch=2, same_lease=True,
        verify_attempts_used=1, max_verify_attempts=3, member_large=False, global_dag=False,
        verifier_request_id=f"pending-{name}",
        verifier_request_json=envelope(name),
    ) | changes


class InspectPending(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.ledger = Path(tmp.name) / "offline #1.sqlite"

    def routes(self, *rows):
        with closing(sqlite3.connect(self.ledger)) as db:
            db.execute("CREATE TABLE beta_routes(request_id TEXT PRIMARY KEY, backend TEXT, "
                       "phase TEXT, origin TEXT, center_id TEXT, created_at REAL)")
            db.executemany("INSERT INTO beta_routes VALUES (?, ?, ?, ?, ?, 999)", rows)
            db.commit()

    def report(self, mcp=(), v4=(), **page):
        def execute(sql, params=()):
            statement = " ".join(sql.lower().split())
            if statement.startswith("set transaction"):
                self.assertIn("read only", statement)
                self.assertIn("repeatable read", statement)
                return
            self.assertTrue(statement.startswith("select "))
            if "search_path" in statement:
                self.assertEqual(params, (page["schema"],))
                self.assertNotIn(page["schema"].lower(), statement)
                self.assertIn("has_schema_privilege", statement)
                return Mock(fetchone=lambda: {"set_config": page["schema"]})
            if "snapshot_epoch" in statement:
                return Mock(fetchone=lambda: {"snapshot_epoch": 1000})
            rows = mcp if "external_verification_jobs" in statement else v4
            if not params:
                oldest = min((row["created_epoch"] for row in rows), default=None)
                return Mock(fetchone=lambda: {"total": len(rows), "oldest_epoch": oldest})
            limit, offset = params
            return Mock(fetchall=lambda: [dict(row) for row in rows[offset:offset + limit]])

        pg = Mock()
        pg.execute.side_effect = execute
        before = self.ledger.read_bytes()
        result = pending.inspect_pending(pg, self.ledger, **page)
        self.assertIn("set transaction", pg.execute.call_args_list[0].args[0].lower())
        if "schema" in page:
            self.assertIn("search_path", pg.execute.call_args_list[1].args[0])
        self.assertEqual(before, self.ledger.read_bytes())
        self.assertIs(result["authorization_checked"], False)
        self.assertNotIn("private-marker", json.dumps(result))
        return result

    def test_six_routes_can_still_leave_one_of_six_pending_jobs_unmatched(self):
        self.routes(
            ("a", "beta", "pending", ORIGIN, "old"),
            ("b", "primary", "accepted", ORIGIN, "old"),
            ("c", "primary", "pending", None, None),
            ("d", "primary", "probe_failed", ORIGIN, "old"),
            ("e", "primary", "pending", "https://private-marker@bad.invalid", "old"),
            ("settled", "beta_dag", "accepted", ORIGIN, "old"),
        )
        result = self.report([job("a"), job("b", verifier_request_id="b"),
                              *map(job, "cdef")])
        self.assertEqual(result["mcp"]["total"], 6)
        self.assertEqual(result["mcp"]["oldest_age_seconds"], 900)
        self.assertIsNone(result["v4"]["oldest_age_seconds"])
        rows = result["mcp"]["rows"]
        self.assertEqual([r["request_id"] for r in rows], list("abcdef"))
        self.assertEqual([r["issue"] for r in rows],
                         [None, None, "missing_owner", "probe", "invalid_route", "missing_route"])
        self.assertEqual([r["ack"] for r in rows[:2]], [False, True])
        self.assertEqual(rows[0]["backend"], "beta_lean")
        self.assertEqual(rows[0]["center_id"], "old")
        self.assertEqual(rows[0]["origin_sha256"], hashlib.sha256(ORIGIN.encode()).hexdigest())
        self.assertEqual(rows[1]["age_seconds"], 900)
        self.assertEqual((rows[1]["status"], rows[1]["phase"]), ("QUEUED", "accepted"))

    def test_bad_envelopes_and_conflicting_ack_never_select_an_owner(self):
        self.routes(("a", "primary", "accepted", ORIGIN, "old"),
                    ("b", "beta_dag", "pending", ORIGIN, "old"))
        missing = json.loads(envelope("a"))
        del missing["manifest_version"]
        broken = [
            "{", "{}", json.dumps(missing), envelope("a")[:-1] + ', "request_id":"b"}',
            envelope("pending-a"), envelope("private-marker/"), envelope(1),
            envelope("a", source="private-marker"), envelope("a", work_id=None),
            envelope("a", environment_id="\ud800"), envelope("a", schema_version=True),
            envelope("a", schema_version=256), envelope("a", work_version=1.0),
            envelope("a", work_version=False), envelope("a", work_version=-1),
            envelope("a", work_version=2**64),
        ]
        jobs = [job(str(i), verifier_request_json=value) for i, value in enumerate(broken)]
        jobs.append(job("a", verifier_request_id="b"))
        result = self.report(jobs)["mcp"]
        self.assertEqual(result["total"], len(jobs))
        self.assertEqual([r["issue"] for r in result["rows"]],
                         ["invalid_envelope"] * len(broken) + ["ack_mismatch"])
        self.assertTrue(all(r["request_id"] is None for r in result["rows"][:-1]))
        for row in result["rows"]:
            self.assertIsNone(row["ack"])
            self.assertIsNone(row["backend"])
            self.assertNotIn("verifier_request_id", row)
            self.assertNotIn("verifier_request_json", row)

    def test_v4_without_recorded_id_does_not_infer_dispatch_from_envelope(self):
        self.routes(("a", "primary", "pending", ORIGIN, "old"))
        blank = dict(project_id="p", delivery_id="d", status="pending_dispatch",
                     verifier_request_id="", verifier_request_json=envelope("a", delivery_id="d"),
                     created_epoch=200)
        sent = dict(blank, delivery_id="e", status="dispatched", verifier_request_id="a",
                    verifier_request_json=envelope("a", delivery_id="e"))
        result = self.report([job("a")], [blank, sent])
        self.assertEqual((result["mcp"]["total"], result["v4"]["total"]), (1, 2))
        first, second = result["v4"]["rows"]
        self.assertEqual(first["issue"], "missing_request_id")
        for key in ("request_id", "ack", "backend"):
            self.assertIsNone(first[key])
        self.assertIsNone(second["issue"])
        self.assertIs(second["ack"], True)
        self.assertEqual((second["backend"], second["age_seconds"]), ("primary", 800))

    def test_complete_owners_on_incompatible_channels_are_still_quarantined(self):
        self.routes(("a", "primary", "pending", ORIGIN, "old"),
                    ("b", "beta_lean", "pending", ORIGIN, "old"),
                    ("c", "beta_dag", "pending", ORIGIN, "old"))
        jobs = [job("a", verifier_channel="pmev"),
                job("b", verifier_channel="pmev", global_dag=True, member_large=True,
                    verifier_request_json=envelope("b", capability="lean4:dag-l2")),
                job("c")]
        v4 = dict(project_id="p", delivery_id="d", status="dispatched", created_epoch=200,
                  verifier_request_id="b", verifier_request_json=envelope("b", delivery_id="d"))
        result = self.report(jobs, [v4])
        rows = result["mcp"]["rows"] + result["v4"]["rows"]
        self.assertEqual([r["issue"] for r in rows], ["invalid_route"] * 4)

    def test_bad_ledger_text_and_contradictory_phases_do_not_hide_later_jobs(self):
        self.routes(("a", "primary", "pending", ORIGIN, "old"),
                    ("b", "primary", "unsent", ORIGIN, "old"),
                    ("c", "primary", "retryable", ORIGIN, "old"),
                    ("d", "primary", "retryable_sync", ORIGIN, "old"),
                    ("e", "primary", "pending", ORIGIN, "old"))
        with closing(sqlite3.connect(self.ledger)) as db:
            db.execute("UPDATE beta_routes SET center_id = CAST(x'FF' AS TEXT) WHERE request_id='a'")
            db.execute("ALTER TABLE beta_routes ADD COLUMN binding TEXT")
            db.executemany("UPDATE beta_routes SET binding = ? WHERE request_id = ?",
                           [(hashlib.sha256(envelope(k).encode()).hexdigest(), k) for k in "bcd"])
            db.commit()
        rows = self.report([job("a"), job("b", verifier_request_id="b"),
                            *map(job, "cde")])["mcp"]["rows"]
        self.assertEqual([r["issue"] for r in rows], ["invalid_route"] * 4 + [None])

    def test_paging_preserves_totals_and_never_migrates_a_legacy_ledger(self):
        with closing(sqlite3.connect(self.ledger)) as db:
            db.execute("CREATE TABLE beta_routes(request_id TEXT PRIMARY KEY, created_at REAL)")
            db.execute("INSERT INTO beta_routes VALUES ('64', 999)")
            db.commit()
        jobs = [job(str(i)) for i in range(65)]
        jobs.append(job("65", created_epoch=1001))
        first, last = [self.report(jobs, limit=64, offset=n)["mcp"] for n in (0, 64)]
        self.assertEqual((first["total"], last["total"]), (66, 66))
        self.assertEqual([r["job_id"] for r in first["rows"] + last["rows"]],
                         [j["job_id"] for j in jobs])
        self.assertEqual(last["rows"][0]["issue"], "missing_owner")
        self.assertEqual(last["rows"][1]["age_seconds"], 0)

    def test_schema_aliases_must_agree_and_use_valid_identifiers(self):
        current, legacy = "PROOFMESH_RUST_PG_SCHEMA", "PROOFMESH_DB_SCHEMA"
        self.assertIsNone(pending.schema_from_env({current: " ", legacy: ""}))
        self.assertEqual(pending.schema_from_env({legacy: "  Old_1 "}), "Old_1")
        self.assertEqual(pending.schema_from_env({current: "_" * 63}), "_" * 63)
        self.assertEqual(pending.schema_from_env({current: "A", legacy: " A "}), "A")
        for env in ({current: "PrivateName", legacy: "OtherName"}, {legacy: "bad.name"},
                    {current: "1bad"}, {current: "a" * 64}):
            with self.assertRaises(ValueError) as error:
                pending.schema_from_env(env)
            for value in env.values():
                self.assertNotIn(value, str(error.exception))

    def test_unavailable_schema_stops_before_any_job_lookup(self):
        self.routes()
        self.assertEqual(self.report([job("a")], schema="MixedCase_1")["mcp"]["total"], 1)
        pg = Mock()
        pg.execute.return_value.fetchone.return_value = None
        with self.assertRaises(ValueError) as error:
            pending.inspect_pending(pg, self.ledger, schema="PrivateName")
        self.assertNotIn("PrivateName", str(error.exception))
        self.assertEqual(pg.execute.call_count, 2)

    def test_cli_rejects_invalid_pages_before_connecting(self):
        for flag, value in (("--limit", "0"), ("--limit", "1001"), ("--offset", "-1")):
            with self.subTest(flag=flag, value=value):
                result = subprocess.run(
                    [sys.executable, "-B", PRODUCTION / "inspect_pmev_pending.py",
                     "--ledger", self.ledger, flag, value],
                    env={}, capture_output=True, timeout=10,
                )
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(flag[2:].encode(), result.stderr.splitlines()[-1])
                self.assertFalse(self.ledger.exists())

    def test_cli_redacts_connection_and_database_errors(self):
        driver = Mock(Error=RuntimeError)
        driver.connect.side_effect = RuntimeError("private-marker from database")
        env = {"PROOFMESH_DATABASE_URL": "postgresql://private-marker.invalid/test"}
        with (
            patch.dict(sys.modules, {"psycopg": driver, "psycopg.rows": Mock()}),
            patch.object(pending, "os", Mock(environ=env)),
            patch.object(sys, "argv", ["inspect", "--ledger", str(self.ledger)]),
            patch.object(sys, "stdout", io.StringIO()) as out,
            patch.object(sys, "stderr", io.StringIO()) as err,
            self.assertRaises(SystemExit) as exit_error,
        ):
            pending.main()
        driver.connect.assert_called_once()
        self.assertEqual(exit_error.exception.code, 1)
        self.assertEqual(out.getvalue(), "")
        self.assertTrue(err.getvalue())
        self.assertNotIn("private-marker", err.getvalue())


if __name__ == "__main__":
    unittest.main()
