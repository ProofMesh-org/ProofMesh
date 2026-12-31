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


def job_id(name):
    return "vj_" + hashlib.sha256(str(name).encode()).hexdigest()[:32]


def envelope(name, **changes):
    # Mirror pm-service's VerifierRequestEnvelope, not the outer Lean payload.
    return json.dumps(dict(
        schema_version=1, request_id=name, project_id="p", bench_id="lean4",
        manifest_version="1", work_id="node", work_version=1, delivery_id=job_id(name),
        capability="lean4:l1-draft", environment_id="private-marker", content_sha256="a" * 64,
    ) | changes)


def job(name, **changes):
    return dict(
        job_id=job_id(name), operation="verify_draft", verifier_channel="default",
        status="QUEUED", created_epoch=100, lease_epoch=2, same_lease=True,
        verify_attempts_used=1, max_verify_attempts=3, member_large=False, global_dag=False,
        router_notifications=True, unconfirmed_since=None, unconfirmed_probes=0,
        quota_released=False, verifying_this_job=False, verifier_request_id=f"pending-{name}",
        verifier_request_json=envelope(name),
    ) | changes


def trace(name, **changes):
    return dict(
        job_id=job_id(name), operation="verify_draft", job_present=True,
        acknowledged=False, refunded=True, late=True, status=None,
        next_attempt_at=1300, attempts=2, verifier_request_json=envelope(name),
        verifier_channel="default", global_dag=False, created_epoch=100,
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

    def tracked_routes(self, *items):
        with closing(sqlite3.connect(self.ledger)) as db:
            db.execute("""CREATE TABLE beta_routes (
                request_id TEXT PRIMARY KEY, created_at REAL, lane TEXT, uncertain INTEGER,
                pool_id TEXT, backend TEXT, phase TEXT, terminal TEXT, binding TEXT,
                origin TEXT, center_id TEXT, generation TEXT, envelope TEXT, environment TEXT
            )""")
            for name, changes in items:
                raw = json.dumps(json.loads(envelope(name)), sort_keys=True, separators=(",", ":"))
                entry = dict(
                    request_id=name, created_at=900, lane="draft", uncertain=None, pool_id=None,
                    backend="primary", phase="accepted", terminal=None, binding="b" * 64,
                    origin=ORIGIN, center_id="old", generation="c" * 32,
                    envelope=hashlib.sha256(raw.encode()).hexdigest(), environment="private-marker",
                ) | changes
                db.execute("INSERT INTO beta_routes VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                           tuple(entry.values()))
            db.commit()

    def report(self, mcp=(), v4=(), followup=(), missing=(), denied=(), **page):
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
            if "pg_catalog.pg_attribute" in statement:
                self.assertIn("has_column_privilege", statement)
                self.assertIn("pg_catalog.to_regclass(%s)", statement)
                table, = params
                columns = {
                    "external_verification_jobs": {
                        "verifier_channel", "payload_meta", "payload_json", "quota_released_at",
                        "unconfirmed_since", "unconfirmed_probes",
                    },
                    "nodes": {"verifying_job_id"},
                    "external_verifier_followup": pending.FOLLOWUP_FIELDS,
                }[table]
                return Mock(fetchall=lambda: [
                    {"attname": k, "readable": k not in denied} for k in columns if k not in missing
                ])
            if "external_verification_jobs" in statement:
                if "payload_json" in missing:
                    self.assertIn("null as frozen_center", statement)
                else:
                    self.assertIn("pg_input_is_valid(j.payload_json, 'jsonb')", statement)
                    self.assertIn("->'formal_compute'->>'center_id'", statement)
            if "external_verifier_followup" in statement:
                self.assertIn("left join external_verification_jobs", statement)
                self.assertIn("f.status is null or f.next_attempt_at is not null", statement)
                self.assertIn("f.operation = 'verify_draft'", statement)
                self.assertIn("f.status in ('passed', 'failed', 'error')", statement)
                self.assertIn("f.notified_at is null", statement)
                self.assertNotIn("j.pending", statement)
                rows = followup
            elif "external_verification_jobs" in statement:
                self.assertIn("where j.pending", statement)
                self.assertIn("n.lease_epoch = j.lease_epoch", statement)
                if "verifying_job_id" in missing:
                    self.assertIn("null as verifying_this_job", statement)
                if "quota_released_at" in missing:
                    self.assertIn("null as quota_released", statement)
                rows = mcp
            else:
                self.assertIn("pm_delivery_verifications", statement)
                rows = v4
            if not params:
                times = [r["created_epoch"] for r in rows if r["created_epoch"] is not None]
                return Mock(fetchone=lambda: {
                    "total": len(rows), "oldest_epoch": min(times, default=None),
                    "unknown_age_count": len(rows) - len(times),
                })
            self.assertIn("order by created_epoch nulls last", statement)
            if "external_verifier_followup" in statement:
                self.assertIn("nulls last, f.job_id limit", statement)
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
        rendered = json.dumps(result, allow_nan=False)
        for value in ("private-marker", "b" * 64, "a" * 64, '"verifier_request_json":',
                      '"request_json":', '"envelope":', '"binding":', '"frozen_center":',
                      '"payload_json":'):
            self.assertNotIn(value, rendered)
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

    def test_refund_and_lost_notification_ack_have_opposite_slot_states(self):
        self.tracked_routes(
            ("a", {"phase": "pending"}),
            ("b", {"terminal": "late-passed-refunded"}),
            ("c", {"terminal": "failed"}),
        )
        report = self.report(followup=[
            trace("a"), trace("b", acknowledged=True, status="passed"),
            trace("c", status="failed", late=False, refunded=False),
        ])
        self.assertEqual(report["missing_columns"], [])
        self.assertEqual(report["mcp"]["total"], 0)
        self.assertEqual(report["followup"]["total"], 3)
        self.assertEqual([r["request_id"] for r in report["open_slots"]["rows"]], ["a"])
        a, b, c = report["followup"]["rows"]
        self.assertEqual([r["kind"] for r in (a, b, c)], ["trace", "notify", "notify"])
        self.assertEqual([r["ack"] for r in (a, b, c)], [False, True, False])
        self.assertEqual([r["terminal_matches"] for r in (a, b, c)], [None, True, True])
        for row in (a, b, c):
            self.assertTrue(row["envelope_matches"])
            self.assertIsNone(row["issue"])
            self.assertEqual(row["age_seconds"], 900)
            self.assertEqual(row["next_attempt_at"], 1300)

    def test_orphan_trace_keeps_original_route_but_does_not_invent_age_or_channel(self):
        self.tracked_routes(
            ("a", {}),
            ("b", {"backend": "beta_lean", "pool_id": "old-pool", "lane": "trial"}),
        )
        items = [trace("a"), trace("b", operation="submit_proof", job_present=False,
                                   verifier_channel=None, created_epoch=None, next_attempt_at=None)]
        for offset in range(3):
            group = self.report(followup=items, limit=1, offset=offset)["followup"]
            self.assertEqual((group["total"], group["unknown_age_count"]), (2, 1))
            self.assertEqual(group["oldest_age_seconds"], 900)
            self.assertEqual([r["job_id"] for r in group["rows"]],
                             [r["job_id"] for r in items[offset:offset + 1]])
            if offset == 1:
                row, = group["rows"]
                self.assertIsNone(row["issue"])
                self.assertIsNone(row["age_seconds"])
                self.assertIsNone(row["verifier_channel"])
                self.assertEqual((row["backend"], row["center_id"]), ("beta_lean", "old"))
                self.assertIn("unscheduled", row["warnings"])
                self.assertIn("missing_job", row["warnings"])
        self.assertIsNone(self.report(followup=items[1:])["followup"]["oldest_age_seconds"])

    def test_followup_conflicts_are_visible_without_revealing_the_envelope(self):
        self.tracked_routes(("a", {}), ("b", {"terminal": "passed"}), ("c", {}))
        conflict, receipt, wrong, invalid = self.report(followup=[
            trace("a", verifier_request_json=envelope("a", work_version=2)),
            trace("b", status="passed"),  # Missing both the late and refunded markers.
            trace("c", verifier_request_json=envelope("c", delivery_id="private-marker")),
            trace("d", verifier_request_json=envelope("d")[:-1] + ', "work_version": 1}'),
        ])["followup"]["rows"]
        self.assertIs(conflict["envelope_matches"], False)
        self.assertEqual(conflict["issue"], "envelope_mismatch")
        self.assertIs(receipt["terminal_matches"], False)
        self.assertEqual(receipt["issue"], "terminal_mismatch")
        self.assertEqual(wrong["issue"], "delivery_mismatch")
        self.assertEqual(invalid["issue"], "invalid_envelope")
        for row in (wrong, invalid):
            self.assertIsNone(row["backend"])

    def test_delivery_binding_is_checked_for_proof_and_draft_without_rejecting_replans(self):
        self.routes(*[(name, "primary", "accepted", ORIGIN, "old") for name in "abcd"])
        report = self.report([
            job("a", operation="submit_proof", verifier_request_json=envelope("a", delivery_id=job_id("b"))),
            job("b", verifier_request_json=envelope("b", delivery_id=job_id("a"))),
            job("c", operation="propose_replan", verifier_request_json=envelope("c", delivery_id="c")),
            job("d", operation="replan_node", verifier_request_json=envelope("d", delivery_id="d")),
        ])
        self.assertEqual([r["issue"] for r in report["mcp"]["rows"]],
                         ["delivery_mismatch", "delivery_mismatch", None, None])

    def test_frozen_center_is_independent_of_the_envelope_and_never_echoed(self):
        rid = "pmformal-" + "d" * 64
        self.tracked_routes((rid, dict(lane="trial", pool_id="pool-a", backend="beta_lean")))
        for center, expected in (("old", True), ("private-marker", False), (None, None),
                                 ("by-origin", None), ("private-marker invalid", None)):
            data = dict(operation="submit_proof", verifier_channel="pmev", frozen_center=center)
            report = self.report([job(rid, **data)], followup=[trace(rid, **data)])
            for group in ("mcp", "followup"):
                row, = report[group]["rows"]
                self.assertIs(row["envelope_matches"], True)
                self.assertIs(row["formal_center_matches"], expected)
                self.assertEqual(row["issue"], "center_mismatch" if expected is False else None)
                self.assertEqual("formal_center_unchecked" in row["warnings"], expected is None)
        with closing(sqlite3.connect(self.ledger)) as db:
            db.execute("UPDATE beta_routes SET center_id='by-origin'")
            db.commit()
        result = self.report([job(rid, operation="submit_proof", frozen_center="old")])
        self.assertIsNone(result["mcp"]["rows"][0]["formal_center_matches"])
        orphan = trace(rid, operation="submit_proof", job_present=False,
                       created_epoch=None, verifier_channel=None)
        result = self.report(followup=[orphan], missing={"payload_json"})
        self.assertIn("external_verification_jobs.payload_json", result["missing_columns"])
        self.assertIn("formal_center_unchecked", result["followup"]["rows"][0]["warnings"])
        with self.assertRaises(ValueError):
            self.report(denied={"payload_json"})

    def test_unscheduled_notification_and_damaged_outbox_id_stay_visible(self):
        self.tracked_routes(("a", {"terminal": "late-passed-refunded"}))
        report = self.report(followup=[
            trace("a", status="passed", next_attempt_at=None),
            trace("b", job_id="private-marker / damaged", job_present=False, created_epoch=None),
        ])
        notify, damaged = report["followup"]["rows"]
        self.assertEqual(report["followup"]["total"], 2)
        self.assertEqual(notify["kind"], "notify")
        self.assertIn("unscheduled", notify["warnings"])
        self.assertTrue(notify["terminal_matches"])
        self.assertEqual(damaged["issue"], "invalid_job_id")
        self.assertIsNone(damaged["job_id"])
        self.assertFalse(self.report(missing={"notified_at"})["followup"]["covered"])

    def test_slots_paginate_all_pools_and_unmatched_routes_without_counting_probes(self):
        auto = dict(backend="beta_lean", pool_id="pool-a", lane="auto")
        self.tracked_routes(
            ("probe", {"lane": "probe"}), ("other", {"lane": None}),
            ("trial", auto | {"lane": "trial"}), ("closed", auto | {"terminal": "failed"}),
            ("unsent", {"phase": "unsent"}), ("no-slot", {"phase": "probe_failed"}),
            ("z", auto | {"pool_id": "pool-b", "phase": "pending", "uncertain": 1}),
            ("y", auto | {"environment": "another"}), ("x", auto),
            ("b", {"lane": "baseline", "pool_id": "pool-a"}), ("a", {"created_at": 10}),
        )
        rows = []
        for offset in range(0, 7, 2):
            group = self.report(limit=2, offset=offset)["open_slots"]
            self.assertTrue(group["covered"])
            self.assertEqual(group["total"], 5)
            self.assertEqual(group["oldest_age_seconds"], 990)
            self.assertEqual(group["unknown_age_count"], 0)
            self.assertEqual(group["primary_total"], 2)
            self.assertEqual(group["auto_by_pool"], {"pool-a": 2, "pool-b": 1})
            rows.extend(group["rows"])
        self.assertEqual([r["request_id"] for r in rows], list("abxyz"))
        self.assertTrue(rows[-1]["uncertain"])

    def test_unavailable_tracking_is_not_an_empty_report_and_permissions_fail_closed(self):
        self.routes(("a", "primary", "pending", ORIGIN, "old"))
        for missing in (pending.FOLLOWUP_FIELDS, {"request_json", "quota_released_at",
                                                   "verifying_job_id"}):
            report = self.report([job("a")], missing=missing)
            self.assertIn("external_verifier_followup.request_json", report["missing_columns"])
            self.assertIn("beta_routes.terminal", report["missing_columns"])
            self.assertTrue(report["mcp"]["covered"])
            self.assertIn("missing_envelope_digest", report["mcp"]["rows"][0]["warnings"])
            for group in ("followup", "open_slots"):
                self.assertIs(report[group]["covered"], False)
                self.assertEqual(report[group]["rows"], [])
                for key in ("total", "oldest_age_seconds", "unknown_age_count"):
                    self.assertIsNone(report[group][key])
        with self.assertRaises(ValueError):
            self.report(denied={"request_json"})

    def test_malformed_ledger_metadata_cannot_leak_or_hide_later_slots(self):
        self.tracked_routes(
            ("a", {"pool_id": "private-marker invalid", "backend": "beta_lean", "lane": "auto"}),
            ("b", {"terminal": "private-marker invalid"}),
            ("c", {"origin": None, "center_id": None, "created_at": "private-marker invalid"}),
        )
        result = self.report([job("a"), job("b"), job("c")])
        self.assertEqual([r["issue"] for r in result["mcp"]["rows"]],
                         ["invalid_route", "invalid_route", "missing_owner"])
        slots = result["open_slots"]
        self.assertEqual(slots["total"], 2)
        self.assertEqual(slots["auto_unknown_pool"], 1)
        self.assertEqual(slots["unknown_age_count"], 1)
        self.assertIsNone(slots["rows"][-1]["age_seconds"])
        self.assertIsNone(slots["rows"][-1]["created_epoch"])
        self.assertEqual([r["request_id"] for r in slots["rows"]], ["a", "c"])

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
