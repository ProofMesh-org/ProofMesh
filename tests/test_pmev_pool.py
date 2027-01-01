"""Local PMEV capacity protocol tests. No production configuration required."""
from __future__ import annotations

import copy
import json
import os
import pathlib
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from unittest.mock import patch

PATH = pathlib.Path(__file__).resolve().parents[1] / "deploy" / "production" / "pmev_pool.py"
# Use the same snapshot type as the production router.
with patch.object(sys, "path", [str(PATH.parent), *sys.path]):
    import pmev_pool as pool


def sample(now: int, worker: str = "a", name: str = "pool") -> dict:
    return {
        "pool_id": name,
        "pool_v2": {
            "pool_id": name, "as_of_ms": now, "valid_until_ms": now + 10_000,
            "l1_environment": "lean436", "cohort": "c" * 64, "shared_free": 1,
            "review_ready": True, "l1": {"free": 1, "members": 2},
            "formal_compute": {"free": 1, "members": 1},
        },
        "total_workers": 1, "online_workers": 1, "busy_slots": 2, "total_slots": 3,
        "queued_jobs": 1, "queued_trusted_jobs": 0, "queued_draft_jobs": 1, "leased_jobs": 2,
        "workers": [{"worker_id": worker, "member_id": worker, "ready": True}],
    }


class PoolReaderTimeTests(unittest.TestCase):
    A, B = "http://127.0.0.1:1", "http://127.0.0.1:2"

    def setUp(self):
        self.wall_ms = 10_000
        self.elapsed_ms = 0
        self.enterContext(patch.object(pool, "_now_ms", lambda: self.wall_ms))
        clock = SimpleNamespace(monotonic=lambda: self.elapsed_ms / 1000)
        self.enterContext(patch.object(pool, "time", clock))
        self.fetch = self.enterContext(patch.object(pool, "_fetch"))

    def advance(self, ms):
        self.wall_ms += ms
        self.elapsed_ms += ms

    def read_once(self, report):
        self.fetch.return_value = report
        reader = pool.PoolReader({"pool": [self.A]}, "one")
        reader.refresh()
        return reader

    def test_only_controlled_refresh_accepts_small_clock_leads(self):
        for offset, lifetime in [(-9999, 10_000), (0, 1), (1200, 10_000), (2000, 30_000)]:
            with self.subTest(offset=offset, lifetime=lifetime):
                start = self.wall_ms + offset
                report = sample(start)
                report["pool_v2"]["valid_until_ms"] = start + lifetime
                if offset > 0:
                    with self.assertRaises(ValueError):
                        pool._merge("pool", [report], self.wall_ms)
                expected = pool._merge("pool", [copy.deepcopy(report)], max(start, self.wall_ms))
                reader = self.read_once(report)
                offer = reader.snapshot("pool")
                self.assertIsInstance(offer, dict)
                self.assertTrue(offer.is_fresh(self.wall_ms / 1000))
                self.assertEqual(json.loads(json.dumps(offer)), expected["pool_v2"])
                stats = reader.stats("pool")
                self.assertIs(type(stats["pool_v2"]), dict)
                self.assertEqual(json.loads(json.dumps(stats)), expected)

    def test_invalid_clock_windows_cannot_authorize_a_snapshot(self):
        for start, end in [
            (12_001, 12_002), (9000, 10_000), (9000, 9999),
            (11_200, 11_200), (11_200, 11_199), (11_200, 41_201),
            (-1, 10_001), (True, 10_001), (10_000.0, 10_001), ("10000", 10_001),
            (10_000, True), (10_000, 10_001.0), (10_000, "10001"),
        ]:
            with self.subTest(start=start, end=end):
                report = sample(self.wall_ms)
                report["pool_v2"].update(as_of_ms=start, valid_until_ms=end)
                reader = self.read_once(report)
                self.assertIsNone(reader.snapshot("pool"))
                self.assertIsNone(reader.stats("pool"))

    def test_far_future_packet_cannot_gain_a_new_lifetime_by_reappearing(self):
        stamp = self.wall_ms + 2500
        late = sample(stamp)
        late["pool_v2"]["valid_until_ms"] = stamp + 1000
        reader = self.read_once(late)
        self.assertIsNone(reader.snapshot())
        # A normal new report must still work after an implausible timestamp.
        self.advance(100)
        self.fetch.return_value = sample(self.wall_ms)
        reader.refresh()
        self.assertIsNotNone(reader.snapshot())
        self.advance(900)
        self.fetch.return_value = late
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.fetch.return_value = sample(stamp + 1)
        reader.refresh()
        self.assertEqual(reader.snapshot()["as_of_ms"], stamp + 1)

    def test_wire_fields_cannot_override_local_snapshot_bounds(self):
        start = self.wall_ms + 1200
        report = sample(start)
        report["pool_v2"].update(valid_until_ms=start + 125, is_fresh=True,
                                 _windows=[], _latest={"wall_end": start + 10_000})
        reader = self.read_once(report)
        offer = reader.snapshot()
        self.assertEqual(reader.stats("pool")["pool_v2"], report["pool_v2"])
        self.assertTrue(offer.is_fresh(self.wall_ms / 1000))
        for field in ("as_of_ms", "valid_until_ms"):
            altered = reader.snapshot()
            altered[field] += 1
            self.assertFalse(altered.is_fresh(self.wall_ms / 1000))
            self.assertEqual(reader.snapshot()[field], report["pool_v2"][field])
        self.assertFalse(offer.is_fresh((self.wall_ms - 1) / 1000))
        self.assertFalse(offer.is_fresh((self.wall_ms + 125) / 1000))
        self.advance(125)
        self.assertIsNone(reader.snapshot())

    def test_short_lifetime_includes_fetch_time(self):
        def delayed_reply(origin, token):
            self.advance(125)
            return report

        self.fetch.side_effect = delayed_reply
        for lifetime in (126, 125):
            with self.subTest(lifetime=lifetime):
                start = self.wall_ms + 1200
                report = sample(start)
                report["pool_v2"]["valid_until_ms"] = start + lifetime
                reader = self.read_once(report)
                if lifetime == 126:
                    self.assertIsNotNone(reader.snapshot())
                    self.advance(1)
                self.assertIsNone(reader.snapshot())
                self.assertIsNone(reader.stats("pool"))

    def test_reread_and_failed_refresh_cannot_renew_a_short_sample(self):
        start = self.wall_ms + 1200
        report = sample(start)
        report["pool_v2"]["valid_until_ms"] = start + 125
        reader = self.read_once(report)
        first = reader.snapshot()
        self.assertTrue(first.is_fresh(self.wall_ms / 1000))
        self.advance(64)
        reader.refresh()
        duplicate = reader.snapshot()
        self.assertTrue(duplicate.is_fresh(self.wall_ms / 1000))
        self.fetch.side_effect = OSError("offline")
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.assertIsNone(reader.stats("pool"))
        self.fetch.side_effect = None
        self.advance(61)
        for offer in (first, duplicate):
            self.assertFalse(offer.is_fresh(self.wall_ms / 1000))
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.fetch.return_value = sample(start)  # Same timestamp, longer advertised life.
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.fetch.return_value = sample(start + 1)
        reader.refresh()
        self.assertEqual(reader.snapshot()["as_of_ms"], start + 1)

    def test_monotonic_deadline_holds_even_with_a_frozen_wall_clock(self):
        report = sample(self.wall_ms + 1200)
        report["pool_v2"]["valid_until_ms"] = report["pool_v2"]["as_of_ms"] + 125
        reader = self.read_once(report)
        offer = reader.snapshot()
        self.elapsed_ms = 124
        self.assertTrue(offer.is_fresh(self.wall_ms / 1000))
        self.elapsed_ms = 125
        self.assertFalse(offer.is_fresh(self.wall_ms / 1000))
        self.assertIsNone(reader.snapshot())
        reader.refresh()
        self.assertIsNone(reader.snapshot())

    def test_wall_expiry_survives_rollback_and_reread(self):
        reader = self.read_once(sample(self.wall_ms - 9999))
        offer = reader.snapshot()
        self.assertTrue(offer.is_fresh(self.wall_ms / 1000))
        self.wall_ms += 1
        self.assertFalse(offer.is_fresh(self.wall_ms / 1000))
        self.assertIsNone(reader.snapshot())
        self.wall_ms -= 1
        self.assertFalse(offer.is_fresh(self.wall_ms / 1000))
        self.assertIsNone(reader.snapshot())
        reader.refresh()
        self.assertIsNone(reader.snapshot())

    def test_already_expired_on_first_fetch_stays_expired_after_rollback(self):
        reader = self.read_once(sample(self.wall_ms - 10_000))
        self.assertIsNone(reader.snapshot())
        self.wall_ms -= 1
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.fetch.return_value = sample(self.wall_ms)
        reader.refresh()
        self.assertIsNotNone(reader.snapshot())

    def test_wall_expiry_while_cache_is_empty_survives_rollback(self):
        reader = self.read_once(sample(self.wall_ms - 9999))
        self.assertIsNotNone(reader.snapshot())
        self.fetch.side_effect = OSError("offline")
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.wall_ms += 1
        self.assertIsNone(reader.snapshot())
        self.wall_ms -= 1
        self.fetch.side_effect = None
        reader.refresh()
        self.assertIsNone(reader.snapshot())

    def test_incomplete_refresh_still_counts_against_a_successful_lanes_lifetime(self):
        start = self.wall_ms + 1200
        reports = {self.B: sample(start, "b")}
        reports[self.B]["pool_v2"]["valid_until_ms"] = start + 125

        def partial_reply(origin, token):
            if origin not in reports:
                raise OSError("offline")
            return reports[origin]

        self.fetch.side_effect = partial_reply
        reader = pool.PoolReader({"pool": [self.A, self.B]}, {self.A: "one", self.B: "two"})
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.advance(125)
        reports[self.A] = sample(self.wall_ms + 1200)
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        reports[self.B] = sample(start + 1, "b")
        reader.refresh()
        self.assertEqual(reader.stats("pool")["total_workers"], 2)

    def test_ahead_lanes_keep_original_order_and_reject_simultaneous_conflicts(self):
        older = sample(self.wall_ms + 1100)
        newer = sample(self.wall_ms + 1200, "b")
        v = newer["pool_v2"]
        v["shared_free"] = v["l1"]["free"] = v["formal_compute"]["free"] = 0
        for left, right in [(older, newer), (newer, older)]:
            reports = {self.A: left, self.B: right}
            self.fetch.side_effect = lambda origin, token, reports=reports: reports[origin]
            reader = pool.PoolReader({"pool": [self.A, self.B]}, {self.A: "one", self.B: "two"})
            reader.refresh()
            self.assertEqual(reader.snapshot(), v)
            reports[self.A] = sample(self.wall_ms + 1300)
            reports[self.B] = sample(self.wall_ms + 1300, "b")
            reader.refresh()
            self.assertEqual(reader.stats("pool")["total_workers"], 2)
            reports[self.A] = sample(self.wall_ms + 1400)
            reports[self.B] = sample(self.wall_ms + 1400, "b")
            reports[self.B]["busy_slots"] = 1
            reader.refresh()
            self.assertIsNone(reader.snapshot())
            self.assertIsNone(reader.stats("pool"))

    def test_longer_lived_lane_cannot_extend_another_lanes_validity(self):
        start = self.wall_ms + 1100
        reports = {self.A: sample(start), self.B: sample(start + 100, "b")}
        reports[self.A]["pool_v2"]["valid_until_ms"] = start + 125
        self.fetch.side_effect = lambda origin, token: reports[origin]
        reader = pool.PoolReader({"pool": [self.A, self.B]}, {self.A: "one", self.B: "two"})
        reader.refresh()
        offer = reader.snapshot()
        self.assertEqual(offer["as_of_ms"], start + 100)
        self.advance(125)
        self.assertFalse(offer.is_fresh(self.wall_ms / 1000))
        self.assertIsNone(reader.snapshot())
        reader.refresh()
        self.assertIsNone(reader.snapshot())

    def test_rejected_stamp_survives_32_later_clock_errors(self):
        stamp = self.wall_ms + 34_000
        old = sample(stamp)
        old["pool_v2"]["valid_until_ms"] = stamp + 125
        reader = self.read_once(old)
        self.addCleanup(reader.close)
        self.assertIsNone(reader.snapshot())
        for i in range(1, 33):
            self.advance(1000)
            self.fetch.return_value = sample(stamp + 1000 * i)
            reader.refresh()
            self.assertIsNone(reader.snapshot())

        # Now only 1 s ahead, the first packet must not get a fresh 125 ms.
        self.advance(1000)
        self.fetch.return_value = old
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.assertIsNone(reader.stats("pool"))
        self.fetch.return_value = sample(self.wall_ms)
        reader.refresh()
        self.assertEqual(reader.snapshot()["as_of_ms"], self.wall_ms)
        self.fetch.return_value = old
        reader.refresh()
        self.assertIsNone(reader.snapshot())

    def test_replaced_snapshot_and_unchanged_lane_keep_their_original_bounds(self):
        stamp = self.wall_ms + 1200
        reports = {self.A: sample(stamp), self.B: sample(stamp + 1, "b")}
        reports[self.A]["pool_v2"]["valid_until_ms"] = stamp + 125
        self.fetch.side_effect = lambda origin, token: reports[origin]
        reader = pool.PoolReader({"pool": [self.A, self.B]}, {self.A: "one", self.B: "two"})
        self.addCleanup(reader.close)
        reader.refresh()
        first = reader.snapshot()
        self.assertTrue(first.is_fresh(self.wall_ms / 1000))
        paused_ms = self.wall_ms + 1
        self.advance(64)
        reader.refresh()
        duplicate = reader.snapshot()
        self.assertEqual(first, duplicate)
        self.assertFalse(first.is_fresh(self.wall_ms / 1000))
        self.assertTrue(duplicate.is_fresh(self.wall_ms / 1000))

        # B is new, but A was first seen before the pause and expires first.
        reports[self.B] = sample(stamp + 2, "b")
        reader.refresh()
        mixed = reader.snapshot()
        self.assertFalse(duplicate.is_fresh(self.wall_ms / 1000))
        self.assertEqual(mixed["as_of_ms"], stamp + 2)
        self.assertFalse(mixed.recovery_after(paused_ms, 0))
        self.advance(61)
        self.assertFalse(mixed.is_fresh(self.wall_ms / 1000))
        self.assertIsNone(reader.snapshot())
        self.assertIsNone(reader.stats("pool"))
        reports[self.A] = sample(stamp + 3)
        reader.refresh()
        self.assertFalse(reader.snapshot().recovery_after(paused_ms, 0))
        reports[self.A] = sample(paused_ms + 2001)
        reports[self.B] = sample(paused_ms + 2002, "b")
        reader.refresh()
        self.assertTrue(reader.snapshot().recovery_after(paused_ms, 0))

    def test_late_reply_cannot_restart_its_lifetime_on_the_next_refresh(self):
        stamp = self.wall_ms + 2000
        old = sample(stamp)
        old["pool_v2"]["valid_until_ms"] = stamp + 125
        entered, release = threading.Event(), threading.Event()
        workers = []

        def delayed(origin, token):
            workers.append(threading.current_thread())
            entered.set()
            if not release.wait(2):
                raise OSError("fixture timeout")
            return old

        self.fetch.side_effect = delayed
        reader = pool.PoolReader({"pool": [self.A]}, "one")
        self.addCleanup(reader.close)
        self.addCleanup(release.set)
        with patch.object(pool, "TIMEOUT", 0.01):
            reader.refresh()
        self.assertTrue(entered.wait(1))
        self.advance(900)
        release.set()
        workers[0].join(1)
        self.assertFalse(workers[0].is_alive())
        self.assertIsNone(reader.snapshot())
        self.advance(900)
        self.fetch.side_effect = None
        self.fetch.return_value = old
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.fetch.return_value = sample(stamp + 1)
        reader.refresh()
        self.assertEqual(reader.snapshot()["as_of_ms"], stamp + 1)


class PoolTests(unittest.TestCase):
    def test_pool_origins_use_the_route_identity_and_reject_aliases(self):
        reader = pool.PoolReader({"west": ["HTTPS://A.EXAMPLE:443/"]}, {"https://a.example": "one"})
        self.addCleanup(reader.close)
        self.assertEqual(reader.pool_for_origin("https://A.example:443"), "west")
        self.assertIsNone(reader.pool_for_origin("https://a.example:444"))
        self.assertTrue(reader.has_origin("west", "https://a.example"))
        self.assertFalse(reader.has_origin("east", "https://a.example"))
        with self.assertRaises(ValueError):
            pool.PoolReader(
                {"west": ["http://[0:0:0:0:0:0:0:1]:80/"], "east": ["http://[::1]"]},
                "one",
            )
        with self.assertRaises(ValueError):
            pool.PoolReader(
                {"west": ["https://a.example"]},
                {"https://a.example:443": "one", "https://A.EXAMPLE/": "two"},
            )

    def test_configuration_can_be_validated_before_monitor_network_io(self):
        config = {"ROUTER_PMEV_POOLS": '{"west":["https://a.example"]}', "ROUTER_PMEV_STATS_TOKEN": "one"}
        with patch.dict(os.environ, config, clear=True), patch.object(pool.PoolReader, "_run") as run:
            reader = pool.PoolReader.from_env(start=False)
            reader.close()
            run.assert_not_called()
            reader = pool.PoolReader.from_env(start=False)
            reader.start()
            reader.close()
            run.assert_called_once_with()

    def test_shared_capacity_across_lanes_in_both_orders(self):
        a, b = sample(100), sample(101, "b")
        for reports in ([a, b], [b, a]):
            report = pool._merge("pool", reports, 102)
            self.assertEqual(report["pool_v2"]["as_of_ms"], 101)
            self.assertEqual(report["pool_v2"]["shared_free"], 1)
            self.assertEqual(report["busy_slots"], 2)
            self.assertEqual(report["queued_jobs"], 1)
            self.assertEqual(report["total_workers"], 2)
            self.assertEqual({w["worker_id"] for w in report["workers"]}, {"a", "b"})
        self.assertEqual(pool._merge("pool", [a, a], 110)["total_workers"], 1)

    def test_wrong_pool_lifetime_and_malformed_values_fail_closed(self):
        for key, value in [
            ("pool_id", "other"), ("as_of_ms", 102), ("valid_until_ms", 101),
            ("valid_until_ms", 99999999), ("cohort", "bad"), ("shared_free", -1),
            ("shared_free", 3), ("review_ready", False),
            ("shared_free", True), ("review_ready", 1), ("l1", {"members": 0, "free": 1}),
            ("formal_compute", {"members": 1, "free": 2}),
        ]:
            bad = sample(100)
            bad["pool_v2"][key] = value
            with self.assertRaises(ValueError, msg=key):
                pool._merge("pool", [bad], 101)
        with self.assertRaises(ValueError):
            pool._merge("other", [sample(100)], 101)
        many = sample(100)
        many["total_slots"] = 5
        many["pool_v2"]["shared_free"] = many["pool_v2"]["l1"]["free"] = 3
        many["pool_v2"]["formal_compute"]["free"] = 3
        with self.assertRaises(ValueError):
            pool._merge("pool", [many], 101)
        conflict = sample(100)
        conflict["busy_slots"] = 1
        with self.assertRaises(ValueError):
            pool._merge("pool", [sample(100), conflict], 101)

    def test_busy_and_missing_review_are_distinct_from_missing_sample(self):
        a = sample(100)
        v = a["pool_v2"]
        v.update(review_ready=False, formal_compute={"free": 0, "members": 0})
        self.assertEqual(pool._merge("pool", [a], 101)["pool_v2"]["l1"]["free"], 1)
        v["shared_free"] = v["l1"]["free"] = 0
        self.assertEqual(pool._merge("pool", [a], 101)["pool_v2"]["shared_free"], 0)

    def test_clipped_aliases_do_not_multiply_hidden_workers(self):
        a = sample(100)
        a.update(details_lane_id="lean", total_workers=3, online_workers=2,
                 quarantined_workers=1, workers_truncated=True)
        b = sample(101, "b")
        b.update(details_lane_id="dag", total_workers=2, online_workers=1,
                 quarantined_workers=1, workers_truncated=True)
        for reports, expected in [([a, a], (3, 2, 1)), ([a, b, a], (5, 3, 2))]:
            result = pool._merge("pool", reports, 102)
            self.assertEqual((result["total_workers"], result["online_workers"],
                              result["quarantined_workers"]), expected)
            self.assertTrue(result["workers_truncated"])
        a.pop("details_lane_id")
        self.assertEqual(pool._merge("pool", [a, a], 102)["total_workers"], 1)

    def test_clipping_preserves_totals(self):
        a, b = sample(100), sample(101, "b")
        a["workers"][0]["label"] = "x" * 700_000
        b["workers"][0]["label"] = "y" * 700_000
        with_limit = pool._bounded(pool._merge("pool", [a, b], 101))
        self.assertTrue(with_limit["worker_details_truncated"])
        self.assertEqual(with_limit["worker_details_total"], 2)
        self.assertEqual(with_limit["worker_details_returned"], 1)
        self.assertEqual(with_limit["total_workers"], 2)
        self.assertLess(len(json.dumps(with_limit)), pool.MAX_BYTES)

    def test_multi_pool_overlap_invalidates_generation(self):
        a, b = "http://127.0.0.1:1", "http://127.0.0.1:2"
        reader = pool.PoolReader({"pool": [a], "other": [b]}, {a: "one", b: "two"})
        self.assertTrue(reader.has_token("two"))
        self.assertFalse(reader.has_token("absent"))
        self.assertEqual(reader.auth_header("pool", a), "Bearer one")
        self.assertEqual(reader.auth_header("other", b), "Bearer two")
        self.assertIsNone(reader.auth_header("other", a))
        self.assertIsNone(reader.auth_header("pool", b))
        with self.assertRaises(ValueError):
            pool.PoolReader({"pool": [a, b]}, {a: "one", b: "one"})
        now = pool._now_ms()
        reports = {a: sample(now), b: sample(now, "b", "other")}
        def lane(url: str, token: str):
            return reports[url] if token == {a: "one", b: "two"}[url] else {}
        with patch.object(pool, "_fetch", lane):
            reader.refresh()
            self.assertIsNone(reader.snapshot())
            self.assertIsNotNone(reader.snapshot("pool"))
            reports[b] = sample(now, "a", "other")
            reader.refresh()
            self.assertIsNone(reader.snapshot("pool"))
            self.assertIsNone(reader.snapshot("other"))

    def test_refresh_reports_outage_without_dispatch_and_retries_failed_ledger(self):
        failures = []

        def record():
            failures.append(True)
            if len(failures) < 3:
                raise OSError("ledger unavailable")

        reader = pool.PoolReader({"pool": ["http://127.0.0.1:1"]}, "one", record)
        with patch.object(pool, "_fetch", return_value=sample(pool._now_ms())):
            reader.refresh()
            self.assertIsNotNone(reader.snapshot())
            with patch.object(pool, "_fetch", side_effect=OSError("offline")):
                reader.refresh()
            reader.refresh()
            self.assertIsNone(reader.snapshot())
            reader.refresh()
            self.assertIsNotNone(reader.snapshot())
        self.assertEqual(len(failures), 3)

    def test_cache_refresh_expiry_redirect_and_authentication(self):
        requests = []

        class Handler(BaseHTTPRequestHandler):
            redirect = False
            truncated = False

            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization")))
                if Handler.redirect:
                    self.send_response(302)
                    self.send_header("Location", "/other")
                    self.end_headers()
                    return
                data = json.dumps(sample(pool._now_ms())).encode()
                self.send_response(200)
                if Handler.truncated:
                    self.send_header("Content-Length", str(len(data) + 1))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *_):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        origin = f"http://127.0.0.1:{server.server_port}"
        env = {
            "ROUTER_PMEV_POOLS": json.dumps({"pool": [origin, origin + "/"]}),
            "ROUTER_PMEV_STATS_TOKEN": "local-fixture",
        }
        with patch.dict(os.environ, env, clear=True):
            reader = pool.PoolReader.from_env()
        self.addCleanup(reader.close)
        self.assertTrue(reader.has_origin("pool", origin))
        until = time.monotonic() + 2
        while reader.snapshot() is None and time.monotonic() < until:
            time.sleep(0.01)
        self.assertEqual(requests, [("/v1/stats", "Bearer local-fixture")])
        reader.snapshot()["l1"]["free"] = 9
        self.assertEqual(reader.snapshot()["l1"]["free"], 1)
        with patch.object(pool, "_now_ms", return_value=reader.snapshot()["valid_until_ms"]):
            self.assertIsNone(reader.snapshot())
            self.assertIsNone(reader.stats("pool"))
        # Complete JSON is insufficient if a promised byte is missing.
        Handler.truncated = True
        with self.assertRaises(ValueError):
            pool._fetch(origin, "local-fixture")
        Handler.truncated = False
        Handler.redirect = True
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.assertTrue(all(path == "/v1/stats" for path, _ in requests))


if __name__ == "__main__":
    unittest.main()
