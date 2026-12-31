"""Local PMEV capacity protocol tests. No production configuration required."""
from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest.mock import patch

PATH = pathlib.Path(__file__).resolve().parents[1] / "deploy" / "production" / "pmev_pool.py"
SPEC = importlib.util.spec_from_file_location("pmev_pool", PATH)
assert SPEC and SPEC.loader
pool = importlib.util.module_from_spec(SPEC)
with patch.object(sys, "path", [str(PATH.parent), *sys.path]):
    SPEC.loader.exec_module(pool)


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

            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization")))
                if Handler.redirect:
                    self.send_response(302)
                    self.send_header("Location", "/other")
                    self.end_headers()
                    return
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(sample(pool._now_ms())).encode())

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
        Handler.redirect = True
        reader.refresh()
        self.assertIsNone(reader.snapshot())
        self.assertTrue(all(path == "/v1/stats" for path, _ in requests))


if __name__ == "__main__":
    unittest.main()
