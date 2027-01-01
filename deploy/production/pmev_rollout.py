"""Per-pool draft admission. All SQL runs in the router's send-claim transaction."""

from __future__ import annotations

import sqlite3
import threading
import time
from typing import TYPE_CHECKING, Any, Callable

if TYPE_CHECKING:
    from pmev_gray_router import RouterConfig


class PrimaryPressure:
    """An unavailable or stale monitor never creates fallback capacity."""

    def __init__(self, read_queue: Callable[[], int], stop_at: int,
                 on_failure: Callable[[], None] | None = None, *, start: bool = True):
        # Publish deadline, observation time and remaining headroom together.
        self.window = (0.0, 0.0, 0)
        self.stop = threading.Event()

        def monitor() -> None:
            retry_pause = False
            while not self.stop.is_set():
                started = time.monotonic()
                observed = time.time()
                try:
                    count = read_queue()
                    ok = type(count) is int and 0 <= count < stop_at
                except (OSError, ValueError, RecursionError):
                    ok = False
                if not ok or retry_pause:
                    self.window = (0.0, 0.0, 0)
                    if on_failure is not None:
                        try:
                            on_failure()
                            retry_pause = False
                        except sqlite3.Error:
                            retry_pause = True
                else:
                    self.window = (started + 2.5, observed, stop_at - count)
                self.stop.wait(1.0)

        self.thread = threading.Thread(target=monitor, name="primary-pressure", daemon=True)
        if start:
            self.start()

    def start(self) -> None:
        self.thread.start()

    def close(self) -> None:
        self.stop.set()
        if self.thread.is_alive():
            self.thread.join(timeout=2)


class Rollout:
    def __init__(self, config: RouterConfig, pressure: PrimaryPressure):
        self.config = config
        self.pressure = pressure
        self.pool_id = config.pool_id

    def primary_check(
        self, window: tuple[float, float, int], since: float, clock: Callable[[], float],
    ) -> tuple[bool, bool]:
        """Return whether the charged window still applies and whether the poll is healthy."""
        # A healthy poll can be published while the caller is descheduled.
        # Date this exact window, not its predecessor.
        current = self.pressure.window
        now = clock()
        deadline, observed, _ = current
        healthy = since <= now and observed <= now and time.monotonic() < deadline
        return healthy and window == current, healthy

    def primary_room(
        self, db: sqlite3.Connection, now: float, window: tuple[float, float, int],
    ) -> bool:
        deadline, observed, remaining = window
        if not (observed <= now and time.monotonic() < deadline):
            return False
        # A burst of initial submissions and fallbacks can share one sample.
        # Charge all claims since the poll began, even if some already ended.
        since_poll = db.execute(
            "SELECT COUNT(*) FROM beta_routes WHERE primary_at>=?", (observed,)
        ).fetchone()[0]
        if since_poll >= remaining:
            return False
        recent = db.execute(
            "SELECT COUNT(*) FROM beta_routes WHERE primary_at>?", (now - 60,)
        ).fetchone()[0]
        active = db.execute(
            """SELECT COUNT(*) FROM beta_routes WHERE backend='primary'
               AND lane IN ('draft','baseline') AND terminal IS NULL
               AND phase IN ('pending','accepted')"""
        ).fetchone()[0]
        return (recent < self.config.primary_drafts_per_minute
                and active < self.config.primary_max_drafts)

    def offer_is_current(
        self, sample: dict[str, Any] | None, now: float, window: tuple[float, float, int],
    ) -> bool:
        deadline, observed, _ = window
        return (
            sample is not None and sample.get("pool_id") == self.pool_id
            and observed <= now and time.monotonic() < deadline
            and self.config.offer_is_current(sample, now)
        )

    def _healthy(
        self, db: sqlite3.Connection, sample: dict[str, Any] | None, now: float,
        row: tuple[int, int] | None, clock: tuple[int, int, int] | None,
        window: tuple[float, float, int],
    ) -> bool:
        last, streak = row or (0, 3)
        paused_ms, pause_order, observed_ms = clock or (0, 0, 0)
        valid = self.offer_is_current(sample, now, window)
        # An ACK can arrive between this observation and settlement. Persist
        # the outage on the claim so a late ACK cannot restart the pool.
        db.execute(
            """UPDATE beta_routes SET uncertain=1 WHERE pool_id=? AND lane='auto'
               AND terminal IS NULL AND phase='pending' AND uncertain IS NOT 1
               AND created_at<=?""",
            (self.pool_id, now - self.config.forward_timeout_secs),
        )
        unresolved = db.execute(
            """SELECT 1 FROM beta_routes WHERE pool_id=? AND lane='auto'
               AND terminal IS NULL AND phase IN ('pending','accepted')
               AND uncertain=1 LIMIT 1""",
            (self.pool_id,),
        ).fetchone()
        # A legacy writer can reset the three-column health row without
        # recording a matching local pause. Establish a new boundary first.
        missing_pause = streak < 3 and not (paused_ms or pause_order)
        if not valid or unresolved or missing_pause or (streak == 0 and observed_ms):
            # Preserve local elapsed order even when wall time moves backwards.
            paused_ms = max(paused_ms, observed_ms, int(now * 1000))
            pause_order = round(time.monotonic() * 1_000_000_000)
            observed_ms = 0
            stamp = max(last, paused_ms, sample["as_of_ms"] if valid else 0)
            streak = 0
            db.execute("DELETE FROM rollout_stage WHERE pool_id=?", (self.pool_id,))
        else:
            assert sample is not None
            stamp = sample["as_of_ms"]
            # Old readers must neither advance the watermark nor reset a
            # recovery already in progress on a different connection.
            if stamp < last:
                return False
            if paused_ms or pause_order:
                if type(sample) is dict:
                    if stamp <= paused_ms:
                        return False
                elif sample.recovery_after(paused_ms, pause_order) is not True:
                    return False
            if row is not None and stamp == last:
                return streak == 3
            # A legacy partial streak lacks evidence of post-pause reads.
            if streak < 3 and not observed_ms:
                streak = 0
            streak = min(3, streak + 1)
            observed_ms = int(now * 1000)
        db.execute(
            "INSERT OR REPLACE INTO rollout_clock (pool_id, paused_ms, pause_order, observed_ms) "
            "VALUES (?,?,?,?)",
            (self.pool_id, paused_ms, pause_order, observed_ms),
        )
        db.execute(
            "INSERT OR REPLACE INTO rollout_health VALUES (?,?,?)",
            (self.pool_id, stamp, streak),
        )
        return streak == 3

    def _next_stage(
        self, db: sqlite3.Connection, env: str, stage: int, since: float, members: int,
    ) -> int:
        supported = 2 if members >= 4 else 1 if members >= 2 else 0
        if stage > supported:
            return supported
        if supported == 0:
            return stage

        def times(lane: str) -> list[float]:
            # Bound work under the writer lock. Compare the 20 latest
            # settled jobs in each lane, within this stage and the last day.
            return [row[0] for row in db.execute(
                """SELECT completed_at-created_at FROM beta_routes
                   WHERE pool_id=? AND environment=? AND lane=?
                   AND created_at>=? AND completed_at>=? AND completed_at>created_at
                   AND terminal IN ('passed','failed') AND uncertain IS NULL
                   ORDER BY completed_at DESC LIMIT 20""",
                (self.pool_id, env, lane, since, since),
            )]

        beta = times("auto")
        if len(beta) < (2 if stage else 20):
            return stage
        primary = times("baseline")
        if not primary:
            return stage

        def p95(values: list[float]) -> float:
            return sorted(values)[(95 * len(values) - 1) // 100]

        baseline = p95(primary)
        if all(t > 1.5 * baseline for t in beta[:2]):
            return max(0, stage - 1)
        if len(primary) == len(beta) == 20 and stage < supported and p95(beta) <= 1.2 * baseline:
            return stage + 1
        return stage

    def choose(
        self, db: sqlite3.Connection, now: float, env: str,
        read_offer: Callable[[], tuple[dict[str, Any] | None, tuple[float, float, int], float]],
    ) -> str | None:
        """Count a distinct compatible ID at most once. Busy opportunities expire."""
        health = db.execute(
            "SELECT sample_ms, healthy FROM rollout_health WHERE pool_id=?", (self.pool_id,)
        ).fetchone()
        clock = db.execute(
            "SELECT paused_ms, pause_order, observed_ms FROM rollout_clock WHERE pool_id=?",
            (self.pool_id,),
        ).fetchone()
        # A normal refresh during the SQL read must not reset a healthy pool.
        # Read only the local cache, immediately before validating the offer.
        sample, window, checked_at = read_offer()
        if sample and sample.get("l1_environment") != env:
            return None
        if checked_at < now:
            sample = None
        if not self._healthy(db, sample, max(now, checked_at), health, clock, window):
            return "draft"
        assert sample is not None
        row = db.execute(
            """SELECT cohort, stage, offers, started_at FROM rollout_stage
               WHERE pool_id=? AND environment=?""", (self.pool_id, env),
        ).fetchone()
        # A solo member may briefly disappear during a recheck. An empty
        # sample cannot identify their replacement. Stay at the low stage,
        # consume (never bank) opportunities and compare the next actual set.
        members = sample["l1"]["members"]
        if not members and row is None:
            return "draft"
        cohort = row[0] if not members else sample["cohort"]
        if row is None or row[0] != cohort:
            stage, offers, started = 0, 0, now
        else:
            _, stage, offers, started = row
            new = self._next_stage(db, env, stage, max(started, now - 86400), sample["l1"]["members"])
            if new != stage:
                stage, offers, started = new, 0, now
        offers = (offers + 1) % (20, 10, 5)[stage]
        db.execute(
            "INSERT OR REPLACE INTO rollout_stage VALUES (?,?,?,?,?,?)",
            (self.pool_id, env, cohort, stage, offers, started),
        )
        if offers or not min(sample["shared_free"], sample["l1"]["free"], sample["l1"]["members"]):
            return "baseline"
        active = db.execute(
            """SELECT COUNT(*) FROM beta_routes WHERE lane='auto' AND pool_id=?
               AND terminal IS NULL AND phase IN ('pending','accepted')""",
            (self.pool_id,),
        ).fetchone()[0]
        pending = db.execute(
            """SELECT 1 FROM beta_routes WHERE lane='auto' AND pool_id=?
               AND terminal IS NULL AND phase='pending' LIMIT 1""",
            (self.pool_id,),
        ).fetchone()
        # Provisional only. RouteStore rechecks the offer after its final
        # INSERT, before committing any send right or rollout counters.
        return "auto" if not pending and active < (1, 2, 4)[stage] else "baseline"
