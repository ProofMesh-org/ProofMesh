"""Exercise formal and automatic draft admission with real cached PMEV reports."""
from __future__ import annotations

import dataclasses
import json
import pathlib
import tempfile
import unittest
from collections.abc import Callable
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

    def _during_twentieth(self, prefix: str, change: Callable[[], None]) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        changed = False

        def tick(sql: str) -> None:
            nonlocal changed
            if sql.startswith(prefix) and not changed:
                change()
                changed = True

        self.store._conn.set_trace_callback(tick)
        self.addCleanup(self.store._conn.set_trace_callback, None)
        self.addCleanup(lambda: self.assertTrue(changed))

    def _outage(self) -> None:
        with patch.object(pool, "_fetch", side_effect=OSError("offline")):
            self.reader.refresh()

    def _assert_paused(self) -> None:
        db = self.store._conn
        self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (0,))
        self.assertIsNone(db.execute("SELECT 1 FROM rollout_stage").fetchone())
        self.assertIsNone(db.execute("SELECT 1 FROM beta_routes WHERE lane='auto'").fetchone())

    def test_expiry_during_stage_read_pauses_before_auto_send(self) -> None:
        self._during_twentieth("SELECT cohort, stage", lambda: self.advance(10))
        self.draft("20", self.primary)
        self._assert_paused()

    def test_outage_during_stage_read_requires_fresh_recovery(self) -> None:
        self._during_twentieth("SELECT cohort, stage", self._outage)
        self.draft("20", self.primary)
        self._assert_paused()
        for i, streak in enumerate((1, 2, 3), 1):
            self.publish(self.stamp + i)
            self.draft(f"restart-{i}", self.primary)
            self.assertEqual(self.store._conn.execute(
                "SELECT healthy FROM rollout_health"
            ).fetchone(), (streak,))
        self.assertEqual(self.store._conn.execute("SELECT offers FROM rollout_stage").fetchone(), (1,))

    def test_outage_during_claim_insert_cannot_leave_an_auto_assignment(self) -> None:
        self._during_twentieth("INSERT INTO beta_routes", self._outage)
        self.draft("20", self.primary)
        self._assert_paused()
        self.publish(self.stamp + 1)
        reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body("20"))
        self.assertEqual(reply.status, 200)
        self.assertEqual(self.send.call_count, 20)

    def test_new_healthy_offer_at_final_read_counts_once(self) -> None:
        self._during_twentieth("SELECT 1 FROM beta_routes WHERE lane='auto'",
                               lambda: self.publish(self.stamp + 1))
        self.draft("20", self.beta)
        db = self.store._conn
        self.assertEqual(db.execute("SELECT sample_ms, healthy FROM rollout_health").fetchone(),
                         (self.stamp + 1, 3))
        self.assertEqual(db.execute("SELECT offers FROM rollout_stage").fetchone(), (0,))

    def test_changed_cohort_during_insert_starts_at_first_offer(self) -> None:
        report = reports.sample(self.stamp + 1, name=self.app.config.pool_id)
        report["pool_v2"]["cohort"] = "b" * 64
        with patch.object(pool, "_fetch", return_value=report):
            self._during_twentieth("INSERT INTO beta_routes", self.reader.refresh)
            self.draft("20", self.primary)
        self.assertEqual(self.store._conn.execute(
            "SELECT cohort, offers FROM rollout_stage"
        ).fetchone(), ("b" * 64, 1))

    def test_lost_capacity_during_final_read_consumes_the_opportunity(self) -> None:
        report = reports.sample(self.stamp + 1, name=self.app.config.pool_id)
        v = report["pool_v2"]
        v["shared_free"] = v["l1"]["free"] = v["formal_compute"]["free"] = 0
        with patch.object(pool, "_fetch", return_value=report):
            self._during_twentieth("SELECT 1 FROM beta_routes WHERE lane='auto'", self.reader.refresh)
            self.draft("20", self.primary)
        self.assertEqual(self.store._conn.execute("SELECT offers FROM rollout_stage").fetchone(), (0,))
        self.publish(self.stamp + 2)
        self.draft("21", self.primary)

    def test_expired_pressure_during_insert_allows_neither_backend(self) -> None:
        self.app.rollout.pressure.window = (self.clock.monotonic() + 1, 0, 1000)
        self._during_twentieth("INSERT INTO beta_routes", lambda: self.advance(1))
        reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body("20"))
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.assertEqual(self.send.call_count, 19)
        self._assert_paused()

    def test_repeated_refresh_bounds_reselection_without_resetting_health(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        inserts = 0

        def tick(sql: str) -> None:
            nonlocal inserts
            if sql.startswith("INSERT INTO beta_routes"):
                inserts += 1
                if inserts <= 4:
                    self.publish(self.stamp + inserts)

        db = self.store._conn
        db.set_trace_callback(tick)
        self.addCleanup(db.set_trace_callback, None)
        self.draft("20", self.primary)
        self.assertEqual(inserts, 3)
        self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (3,))
        self.assertEqual(db.execute("SELECT offers FROM rollout_stage").fetchone(), (0,))
        self.assertEqual(db.execute("SELECT lane FROM beta_routes WHERE request_id='20'").fetchone(),
                         ("baseline",))

    def test_identical_refresh_at_insert_and_outage_after_commit_never_resend(self) -> None:
        self._during_twentieth("INSERT INTO beta_routes", lambda: self.publish(self.stamp))

        def after_commit(**kwargs):
            self.assertFalse(self.store._conn.in_transaction)
            self._outage()
            return fixtures._ack(**kwargs)

        self.send.side_effect = after_commit
        self.draft("20", self.beta)
        reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body("20"))
        self.assertEqual(reply.status, 200)
        self.assertEqual(self.send.call_count, 20)
        self.assertEqual(self.store._conn.execute(
            "SELECT lane, phase FROM beta_routes WHERE request_id='20'"
        ).fetchone(), ("auto", "accepted"))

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
