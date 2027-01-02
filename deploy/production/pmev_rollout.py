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

    def primary_room(self, db: sqlite3.Connection, now: float) -> bool:
        deadline, observed, remaining = self.pressure.window
        if deadline <= time.monotonic() or now < observed:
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

    def _healthy(
        self, db: sqlite3.Connection, sample: dict[str, Any] | None, now: float,
    ) -> bool:
        row = db.execute(
            "SELECT sample_ms, healthy FROM rollout_health WHERE pool_id=?", (self.pool_id,)
        ).fetchone()
        last, streak = row or (0, 3)
        deadline, observed, _ = self.pressure.window
        valid = (
            sample is not None and sample["pool_id"] == self.pool_id
            and sample["as_of_ms"] <= now * 1000 < sample["valid_until_ms"]
            and observed <= now and deadline > time.monotonic()
        )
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
        if not unresolved and valid and sample["as_of_ms"] < last:
            # An older reader must neither count as recovery nor move the
            # recovery watermark forward while waiting for the next sample.
            return False
        if not valid or unresolved:
            streak = 0
            db.execute("DELETE FROM rollout_stage WHERE pool_id=?", (self.pool_id,))
        elif sample["as_of_ms"] > last:
            streak = min(3, streak + 1)
        stamp = max(last, sample["as_of_ms"]) if valid else max(last, int(now * 1000))
        db.execute(
            "INSERT OR REPLACE INTO rollout_health VALUES (?,?,?)",
            (self.pool_id, stamp, streak),
        )
        return streak == 3

    def _next_stage(
        self, db: sqlite3.Connection, env: str, stage: int, since: float, now: float, members: int,
    ) -> tuple[int, int]:
        """Return the next stage and its offer budget for this decision only."""
        supported = 2 if members >= 4 else 1 if members >= 2 else 0
        if stage > supported:
            return supported, 1
        if supported == 0:
            return stage, 1

        def times(lane: str) -> list[float]:
            # Bound work under the writer lock. Compare the 20 latest
            # settled jobs in each lane, within this stage and the last day.
            # A clock rollback can leave a settlement ahead of this claim.
            return [row[0] for row in db.execute(
                """SELECT completed_at-created_at FROM beta_routes
                   WHERE pool_id=? AND environment=? AND lane=?
                   AND created_at>=? AND completed_at BETWEEN ? AND ? AND completed_at>created_at
                   AND terminal IN ('passed','failed') AND uncertain IS NULL
                   ORDER BY completed_at DESC LIMIT 20""",
                (self.pool_id, env, lane, since, since, now),
            )]

        beta = times("auto")
        if len(beta) < (2 if stage else 20):
            return stage, 1
        primary = times("baseline")
        if not primary:
            return stage, 1

        def p95(values: list[float]) -> float:
            return sorted(values)[(95 * len(values) - 1) // 100]

        baseline = p95(primary)
        if all(t > 1.5 * baseline for t in beta[:2]):
            return max(0, stage - 1), 1
        if len(primary) == len(beta) == 20 and p95(beta) <= 1.2 * baseline:
            if stage < supported:
                return stage + 1, 1
            if stage == 2:
                return stage, self.config.high_draft_offers
        return stage, 1

    def choose(
        self, db: sqlite3.Connection, now: float, env: str, sample: dict[str, Any] | None,
    ) -> str:
        """Count a distinct compatible ID at most once. Busy opportunities expire."""
        if not self._healthy(db, sample, now):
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
        budget = 1
        if row is None or row[0] != cohort:
            stage, offers, started = 0, 0, now
        else:
            _, stage, offers, started = row
            new, budget = self._next_stage(db, env, stage, max(started, now - 86400), now, members)
            if new != stage:
                stage, offers, started = new, 0, now
        period = (20, 10, 5)[stage]
        offers = (offers + 1) % period
        db.execute(
            "INSERT OR REPLACE INTO rollout_stage VALUES (?,?,?,?,?,?)",
            (self.pool_id, env, cohort, stage, offers, started),
        )
        # Keep the original last offer. Extra offers use the end of the same
        # cycle, always reserving the first ID as a primary comparison.
        if 0 < offers <= period - budget:
            return "baseline"
        if not min(sample["shared_free"], sample["l1"]["free"], members):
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
        return "auto" if not pending and active < (1, 2, 4)[stage] else "baseline"
