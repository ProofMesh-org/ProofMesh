"""Exercise formal and automatic draft admission with real cached PMEV reports."""
from __future__ import annotations

import dataclasses
import json
import pathlib
import tempfile
import unittest
from unittest.mock import Mock, patch

if __package__:
    from . import test_pmev_formal_wait as wait
    from . import test_pmev_gray_router as fixtures
    from . import test_pmev_pool as reports
else:
    import test_pmev_formal_wait as wait
    import test_pmev_gray_router as fixtures
    import test_pmev_pool as reports

router, pool = fixtures.router_mod, reports.pool


class PoolRoutingTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        path = str(pathlib.Path(tmp) / "routes.db")
        cfg = dataclasses.replace(wait._config(path), auto_draft=True)
        self.clock = wait._clock()
        self.clock.time_ns.side_effect = lambda: round(self.clock.time() * 1000) * 1_000_000
        for module in (router, fixtures.rollout_mod, pool):
            self.enterContext(patch.object(module, "time", self.clock))
        self.stamp = pool._now_ms() + 1200
        self.send = self.enterContext(
            patch.object(router, "forward_http", side_effect=fixtures._ack)
        )
        self.reader = pool.PoolReader({cfg.pool_id: [cfg.beta_url]}, cfg.beta_submit_token)
        self.addCleanup(self.reader.close)
        self.store = router.RouteStore(cfg.db_path)
        self.addCleanup(self.store.close)
        pressure = Mock(window=(float("inf"), 0, 1000))
        self.app = router.PmevGrayRouterApp(
            cfg, self.store, pools=self.reader, rollout=fixtures.rollout_mod.Rollout(cfg, pressure),
        )
        self.beta = cfg.beta_url + fixtures._ADMIT
        self.primary = cfg.primary_url + fixtures.LEAN

    def publish(self, stamp: int, *, empty: bool = False) -> None:
        report = reports.sample(stamp, name=self.app.config.pool_id)
        if empty:
            report["pool_v2"]["formal_compute"] = {"members": 0, "free": 0}
        with patch.object(pool, "_fetch", return_value=report):
            self.reader.refresh()

    def advance(self, seconds: float) -> None:
        self.clock.time.return_value = round(self.clock.time() + seconds, 3)
        self.clock.monotonic.return_value += seconds

    def expire_at_claim(self) -> None:
        # A request can block before BEGIN IMMEDIATE. Reach its local 10 s
        # expiry at the lock, while the raw report still has 1200 ms left.
        before = self.clock.monotonic()

        def tick(sql: str) -> None:
            if sql == "BEGIN IMMEDIATE" and self.clock.monotonic() == before:
                self.advance(10)

        self.store._conn.set_trace_callback(tick)
        self.addCleanup(self.store._conn.set_trace_callback, None)

    def draft(self, rid: str, expected: str) -> None:
        before = self.send.call_count
        reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body(rid))
        self.assertEqual(reply.status, 200)
        self.assertEqual(self.send.call_count, before + 1)
        self.assertEqual(self.send.call_args.kwargs["url"], expected)

    def test_formal_accepts_fast_clock_but_rechecks_expiry_at_claim(self) -> None:
        self.publish(self.stamp)
        self.assertEqual(wait._submit(self.app, wait.A).status, 200)
        self.assertEqual(self.send.call_args.kwargs["url"], self.beta)
        self.expire_at_claim()
        reply = wait._submit(self.app, wait.B)
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.clock.sleep.assert_not_called()
        self.send.assert_called_once()

    def test_report_replaced_while_claim_blocks_cannot_send_formal(self) -> None:
        self.publish(self.stamp)
        self.clock.sleep.side_effect = self.advance
        claim = self.store.claim

        def changed(*args, **kwargs):
            self.advance(0.1)
            self.publish(self.stamp + 100, empty=True)
            return claim(*args, **kwargs)

        with patch.object(self.store, "claim", changed):
            self.assertEqual(wait._submit(self.app, wait.A).status, 503)
        self.send.assert_not_called()

    def test_healthy_refresh_while_claim_blocks_preserves_both_lanes(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        claim = self.store.claim

        def refreshed(*args, **kwargs):
            self.publish(self.stamp)
            return claim(*args, **kwargs)

        with patch.object(self.store, "claim", refreshed):
            self.draft("20", self.beta)
            self.assertEqual(wait._submit(self.app, wait.A).status, 200)
        self.assertEqual(self.send.call_args.kwargs["url"], self.beta)

    def test_report_taken_before_outage_cannot_count_as_recovery(self) -> None:
        self.publish(self.stamp)
        claim = self.store.claim

        def outage(*args, **kwargs):
            self.advance(1)
            with patch.object(pool, "_fetch", side_effect=OSError("offline")):
                self.reader.refresh()
            self.store.pause_pool(self.app.config.pool_id)
            return claim(*args, **kwargs)

        with patch.object(self.store, "claim", outage):
            self.draft("outage", self.primary)
        self.assertEqual(self.store._conn.execute("SELECT healthy FROM rollout_health").fetchone(), (0,))

    def _replace_during_health_read(self, report: dict | None) -> None:
        def tick(sql: str) -> None:
            if sql.startswith("SELECT sample_ms, healthy FROM rollout_health"):
                with patch.object(pool, "_fetch", return_value=report,
                                  side_effect=OSError("offline") if report is None else None):
                    self.reader.refresh()

        self.store._conn.set_trace_callback(tick)
        self.addCleanup(self.store._conn.set_trace_callback, None)

    def test_refresh_during_health_read_uses_the_new_offer(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        self._replace_during_health_read(reports.sample(self.stamp + 1, name=self.app.config.pool_id))
        self.draft("20", self.beta)
        persisted = self.store._conn.execute("SELECT * FROM rollout_health").fetchone()
        self.assertEqual(persisted, (self.app.config.pool_id, self.stamp + 1, 3))

    def test_outage_during_health_read_does_not_use_previous_capacity(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        self._replace_during_health_read(None)
        self.draft("20", self.primary)
        self.assertEqual(self.store._conn.execute("SELECT healthy FROM rollout_health").fetchone(), (0,))

    def test_formal_wait_requires_newer_raw_stamp_even_with_clock_skew(self) -> None:
        self.publish(self.stamp, empty=True)

        def tick(seconds: float) -> None:
            self.advance(seconds)
            self.assertLessEqual(self.clock.sleep.call_count, 2)
            self.publish(self.stamp + self.clock.sleep.call_count - 1)

        self.clock.sleep.side_effect = tick
        self.assertEqual(wait._submit(self.app, wait.A).status, 200)
        self.assertEqual(self.clock.sleep.call_count, 2)
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.beta)

    def test_draft_twentieth_offer_rechecks_expiry_at_claim(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        self.expire_at_claim()
        self.draft("20", self.primary)
        health = self.store._conn.execute("SELECT healthy FROM rollout_health").fetchone()
        self.assertEqual(health, (0,))

    def test_draft_recovery_counts_three_distinct_raw_stamps_then_one_in_twenty(self) -> None:
        self.draft("missing", self.primary)
        for i, (offset, streak) in enumerate(((0, 1), (0, 1), (1, 2), (2, 3))):
            self.advance(0.1)
            self.publish(self.stamp + offset)
            self.draft(f"recover-{i}", self.primary)
            row = self.store._conn.execute(
                "SELECT sample_ms, healthy FROM rollout_health"
            ).fetchone()
            self.assertEqual(row, (self.stamp + offset, streak))
        # The third distinct report admitted the first baseline draft.
        for i in range(2, 20):
            self.draft(str(i), self.primary)
        self.draft("20", self.beta)


if __name__ == "__main__":
    unittest.main()
