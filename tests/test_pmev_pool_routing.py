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
        # A new stamp in the fast-clock overlap could have been collected
        # by another router before the outage. It cannot count as recovery.
        self.advance(0.1)
        self.publish(self.stamp + 1)
        self.draft("ambiguous", self.primary)
        self._assert_paused()
        self.advance(1)
        for i, streak in enumerate((1, 2, 3), 1):
            self.publish(self.stamp + 1000 + i)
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
        # Beyond the possible pre-pause clock lead, only distinct raw
        # timestamps count. Repeated observations still cannot advance it.
        self.advance(1)
        self.stamp += 1000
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

    def _reject_future_primary_at_twentieth(self, prefix: str) -> None:
        db = self.store._conn
        pressure = self.app.rollout.pressure
        deadline, now = self.clock.monotonic() + 2, self.clock.time()
        pressure.window = (deadline, now, 1000)
        future = (deadline, now + 0.001, 1000)
        self._during_twentieth(prefix, lambda: setattr(pressure, "window", future))
        self.assertEqual(db.execute("SELECT stage, offers FROM rollout_stage").fetchone(), (0, 19))
        body = fixtures._body("20")

        def rejected() -> None:
            reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, body)
            self.assertEqual(reply.status, 503)
            self.assertIs(json.loads(reply.body)["uncommitted"], True)
            self.assertEqual(self.send.call_count, 19)
            self.assertEqual(db.execute(
                "SELECT backend, lane, phase, primary_at FROM beta_routes WHERE request_id='20'"
            ).fetchall(), [("primary", "draft", "unsent", None)])
            self._assert_paused()

        rejected()
        db.set_trace_callback(None)
        self.assertEqual(pressure.window, future)
        original = self.store.get("20")
        self.assertTrue(original.generation)
        pressure.window = (deadline, now, 1000)
        with patch.object(self.reader, "snapshot") as snapshot:
            rejected()
            snapshot.assert_not_called()
        self.assertEqual(self.store.get("20"), original)

    def test_primary_one_ms_ahead_before_selection_pauses_both_lanes(self) -> None:
        self._reject_future_primary_at_twentieth("BEGIN IMMEDIATE")

    def test_primary_one_ms_ahead_at_insert_rolls_back_auto(self) -> None:
        self._reject_future_primary_at_twentieth("INSERT INTO beta_routes")
        # Observation exactly at local time admits the next opportunity after recovery.
        for i in range(1, 4):
            self.advance(1)
            self.app.rollout.pressure.window = (self.clock.monotonic() + 2, self.clock.time(), 1000)
            self.publish(self.stamp + i * 1000)
            self.draft(f"recover-{i}", self.primary)
        for i in range(2, 20):
            self.draft(f"next-{i}", self.primary)
        self.draft("next-20", self.beta)

    def test_formal_rechecks_before_committing_a_send(self) -> None:
        for i, prefix in enumerate((
            "INSERT INTO beta_routes", "UPDATE beta_routes SET phase='pending'",
            "DELETE FROM route_waits",
        )):
            changes = ["offline", "expiry", "refresh", "lower_at_limit", "lower_over_limit"]
            if prefix.startswith("DELETE"):
                changes.extend(("wall_deadline", "mono_deadline"))
            for j, change in enumerate(changes):
                with self.subTest(write=prefix, change=change):
                    self._formal_at_write(f"pmformal-{10 * i + j:064x}", prefix, change)

    def _formal_at_write(self, rid: str, prefix: str, change: str) -> None:
        db = self.store._conn
        waiting = not prefix.startswith("INSERT")
        allowed = change in ("refresh", "lower_at_limit")
        cfg = dataclasses.replace(self.app.config, formal_signature_max_bytes=65_536)
        self.app.config = cfg
        signature = "α" * 8192 + ("x" if change == "lower_over_limit" else "")
        self.clock.sleep.reset_mock()
        self.send.reset_mock()
        stamp = pool._now_ms() + 2000
        slot = None

        def publish_ready() -> None:
            # Expire only the local cache window, well inside the 3 s wait.
            ready = stamp + int(waiting)
            report = reports.sample(ready, name=cfg.pool_id)
            if change == "expiry":
                report["pool_v2"]["valid_until_ms"] = ready + 125
            with patch.object(pool, "_fetch", return_value=report):
                self.reader.refresh()

        def wake(seconds: float) -> None:
            nonlocal slot
            self.assertTrue(waiting)
            self.assertIsNone(slot)
            slot = db.execute(
                "SELECT generation,deadline_wall,deadline_mono FROM route_waits WHERE request_id=?",
                (rid,),
            ).fetchone()
            self.assertIsNotNone(slot)
            self.advance(seconds)
            publish_ready()

        if waiting:
            self.publish(stamp, empty=True)
        else:
            publish_ready()
        self.clock.sleep.side_effect = wake
        injected = []

        def tick(sql: str) -> None:
            if injected or not " ".join(sql.split()).startswith(prefix):
                return
            # SQLite can repeat a trace for triggers and swallow callback errors.
            injected.append("started")
            if change == "offline":
                self._outage()
            elif change == "expiry":
                self.advance(0.125)
            elif change == "refresh":
                self.advance(0.01)
                self.publish(stamp + 2)
            elif change == "wall_deadline":
                self.clock.time.return_value = slot[1]
            elif change == "mono_deadline":
                self.clock.monotonic.return_value = slot[2]
            else:
                self.app.config = dataclasses.replace(cfg, formal_signature_max_bytes=16_384)
            injected.append("done")

        db.set_trace_callback(tick)
        try:
            reply = wait._submit(self.app, rid, signatures=[signature])
        finally:
            db.set_trace_callback(None)
        self.assertEqual(injected, ["started", "done"])
        self.assertFalse(db.in_transaction)
        self.assertEqual(self.send.call_count, int(allowed))
        self.assertIsNone(db.execute("SELECT 1 FROM route_waits").fetchone())
        route = self.store.get(rid)
        self.assertEqual((route.lane, route.phase), ("trial", "accepted" if allowed else "unsent"))
        self.assertTrue(route.matches(cfg.target(router.BACKEND_BETA_LEAN)))
        self.assertEqual(route.pool_id, cfg.pool_id)
        self.assertTrue(route.generation)
        if waiting:
            self.assertEqual(route.generation, slot[0])
        self.advance(0.01)
        self.publish(pool._now_ms() + 2000)
        self.assertIsNotNone(self.reader.snapshot(cfg.pool_id))
        with patch.object(self.reader, "snapshot", side_effect=AssertionError("replay sampled")):
            replay = wait._submit(self.app, rid, signatures=[signature])
        self.assertEqual(self.store.get(rid), route)
        self.assertEqual(self.clock.sleep.call_count, int(waiting))
        for response in (reply, replay):
            self.assertEqual(response.status, 200 if allowed else 503)
            data = json.loads(response.body)
            self.assertEqual(data["request_id"], rid)
            if not allowed:
                self.assertIs(data["uncommitted"], True)
        if allowed:
            self.assertEqual(json.loads(replay.body)["status"], "replayed")
            self.send.assert_called_once()
            self.assertEqual(self.send.call_args.kwargs["url"], self.beta)
        else:
            self.send.assert_not_called()

    def _assert_recovery_excludes_cached_report(self, stamp: int) -> None:
        # The report is still valid and ahead of the local recovery boundary.
        # Its local observation predates the pause or settlement.
        self.assertGreater(stamp, pool._now_ms())
        db = self.store._conn
        boundary = db.execute("SELECT paused_ms FROM rollout_clock").fetchone()[0]
        for i, offset in enumerate((0, 0, 1, 1, 2, 3)):
            current = stamp if not i else boundary + 2000 + offset
            if i:
                self.advance(0.1)
                self.publish(current)
            self.assertEqual(self.reader.snapshot()["as_of_ms"], current)
            self.draft(f"recover-{i}", self.primary)
            self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (offset,))
            self.assertEqual(db.execute("SELECT offers FROM rollout_stage").fetchone(),
                             (1,) if offset == 3 else None)

    def test_refetching_fast_report_after_outage_cannot_start_recovery(self) -> None:
        self.publish(self.stamp)
        self.assertEqual(self.reader.snapshot()["as_of_ms"], self.stamp)
        self.advance(1)
        self._outage()
        self.assertIsNone(self.reader.snapshot())
        self.store.pause_pool(self.app.config.pool_id)
        self.advance(0.01)
        self.publish(self.stamp)
        self._assert_recovery_excludes_cached_report(self.stamp)

    def test_fast_report_collected_before_settlement_cannot_start_recovery(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        self.draft("20", self.beta)
        self.advance(2)
        self.send.side_effect = router.UpstreamUnreachableError("timeout", uncommitted=False)
        self.assertEqual(wait._poll(self.app, "20").status, 503)
        self.send.side_effect = fixtures._ack
        self.assertEqual(self.store._conn.execute(
            "SELECT uncertain, terminal FROM beta_routes WHERE request_id='20'"
        ).fetchone(), (1, None))

        # Do not consume this report until the original request has settled.
        self.advance(0.1)
        stamp = self.stamp + 2100
        self.publish(stamp)
        self.advance(0.3)
        terminal = dict(request_id="20", request=json.loads(fixtures._body("20"))["request"],
                        status="passed", late=False, refunded=False)
        reply = self.app.handle("POST", "/v1/record_terminal", fixtures._SETTLE,
                                json.dumps(terminal).encode())
        self.assertEqual(reply.status, 200)
        self.assertEqual(self.store._conn.execute(
            "SELECT terminal FROM beta_routes WHERE request_id='20'"
        ).fetchone(), ("passed",))
        self._assert_recovery_excludes_cached_report(stamp)

    def test_primary_turns_invalid_during_transfer_after_a_refusal(self) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        db = self.store._conn
        pressure = self.app.rollout.pressure
        seen = []

        def tick(sql: str) -> None:
            if sql.startswith("UPDATE beta_routes SET backend="):
                seen.append(True)
                pressure.window = (self.clock.monotonic() + 2, self.clock.time() + 0.001, 1000)

        self.send.side_effect = router.UpstreamUnreachableError("refused", uncommitted=True)
        db.set_trace_callback(tick)
        try:
            reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body("20"))
        finally:
            db.set_trace_callback(None)
        self.assertTrue(seen)
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], True)
        self.assertEqual(db.execute(
            "SELECT phase, primary_at, lane FROM beta_routes WHERE request_id='20'"
        ).fetchone(), ("unsent", None, "auto"))
        self.assertEqual(self.send.call_count, 20)
        self.assertEqual(self.send.call_args.kwargs["url"], self.beta)
        self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (0,))

    def test_normal_primary_refresh_during_last_reselection_preserves_progress(self) -> None:
        self._last_primary_refresh(during_read=False)

    def test_new_poll_on_final_read_cancels_charge_without_pausing(self) -> None:
        self._last_primary_refresh(during_read=True)

    def _last_primary_refresh(self, *, during_read: bool) -> None:
        self.publish(self.stamp)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        db = self.store._conn
        inserts = 0

        def tick(sql: str) -> None:
            nonlocal inserts
            if sql.startswith("INSERT INTO beta_routes"):
                inserts += 1
                if inserts <= 2:
                    self.publish(self.stamp + inserts)
                elif during_read:
                    # Let the monitor publish after we enter the final check.
                    def read_window():
                        old = self.clock.time()
                        self.advance(0.01)
                        return (self.clock.monotonic() + 1, old + 0.001, 1000)

                    class Pressure:
                        window = property(lambda _: read_window())

                    self.app.rollout.pressure = Pressure()
                else:
                    self.app.rollout.pressure.window = (self.clock.monotonic() + 1, self.clock.time(), 1000)

        db.set_trace_callback(tick)
        try:
            reply = self.app.handle("POST", fixtures.LEAN, fixtures._AUTH, fixtures._body("20"))
        finally:
            db.set_trace_callback(None)
        self.assertEqual(inserts, 3)
        self.assertEqual(reply.status, 503)
        self.assertEqual(self.send.call_count, 19)
        self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (3,))
        self.assertEqual(db.execute("SELECT offers FROM rollout_stage").fetchone(), (0,))
        self.assertEqual(db.execute(
            "SELECT phase, primary_at FROM beta_routes WHERE request_id='20'"
        ).fetchone(), ("unsent", None))

    def test_new_poll_during_selection_uses_its_own_charge_window(self) -> None:
        self.publish(self.stamp)
        old = self.clock.time()
        polls = []

        def read_window():
            if not polls:
                self.advance(0.01)
            polls.append(self.clock.time())
            return (self.clock.monotonic() + 1, old + 0.001, 1000)

        class Pressure:
            window = property(lambda _: read_window())

        self.app.rollout.pressure = Pressure()
        self.draft("first", self.primary)
        db = self.store._conn
        self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), (3,))
        self.assertEqual(db.execute("SELECT offers FROM rollout_stage").fetchone(), (1,))
        self.assertEqual(db.execute("SELECT primary_at FROM beta_routes").fetchone(), (self.clock.time(),))

    def test_wall_rollback_does_not_revive_a_pre_pause_read(self) -> None:
        started = pool._now_ms()
        self.publish(started)
        self.draft("first", self.primary)
        self.advance(1.1)
        self.publish(started + 2300)
        # Even the raw stamp clears the 2 s guard. Its local fetch preceded
        # the pause, despite the apparent order of the two wall times.
        self.clock.time.return_value = (started - 5) / 1000
        self.store.pause_pool(self.app.config.pool_id)
        self.clock.time.return_value = (started + 1101) / 1000
        self.draft("after", self.primary)
        self._assert_paused()
        # A peer retrieving the old report for the first time immediately
        # after the wall clock catches up must not certify that report either.
        cfg = self.app.config
        self.reader = pool.PoolReader({cfg.pool_id: [cfg.beta_url]}, cfg.beta_submit_token)
        self.addCleanup(self.reader.close)
        self.app.pools = self.reader
        self.advance(0.1)
        self.publish(started + 2300)
        self.draft("after-peer", self.primary)
        self._assert_paused()
        self.advance(1.1)
        self.publish(pool._now_ms() + 1200)
        self.draft("fresh", self.primary)
        self.assertEqual(self.store._conn.execute("SELECT healthy FROM rollout_health").fetchone(), (1,))

    def test_fast_clock_cannot_hide_a_stale_restart(self) -> None:
        self.publish(self.stamp + 800)
        for i in range(1, 20):
            self.draft(str(i), self.primary)
        db = self.store._conn
        for delay, expected in ((10, (3,)), (21, (0,))):
            self.advance(delay)
            reopened = router.RouteStore(self.app.config.db_path)
            try:
                reopened.pause_pool(self.app.config.pool_id, stale_only=True)
            finally:
                reopened.close()
            self.assertEqual(db.execute("SELECT healthy FROM rollout_health").fetchone(), expected)
        self.assertIsNone(db.execute("SELECT 1 FROM rollout_stage").fetchone())
        self.publish(pool._now_ms() + 1200)
        self.draft("20", self.primary)

    def test_new_reader_cannot_recount_an_ambiguous_fast_report(self) -> None:
        self.publish(self.stamp)
        self.advance(1)
        self.store.pause_pool(self.app.config.pool_id)
        self.advance(0.01)
        cfg = self.app.config
        self.reader = pool.PoolReader({cfg.pool_id: [cfg.beta_url]}, cfg.beta_submit_token)
        self.addCleanup(self.reader.close)
        self.app.pools = self.reader
        self.publish(self.stamp)
        self.draft("new-reader", self.primary)
        self._assert_paused()
        self.advance(2)
        self.publish(pool._now_ms() + 1200)
        self.draft("later", self.primary)
        self.assertEqual(self.store._conn.execute("SELECT healthy FROM rollout_health").fetchone(), (1,))


if __name__ == "__main__":
    unittest.main()
