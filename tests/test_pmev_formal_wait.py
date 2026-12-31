"""Crash and concurrency boundaries of the public L1 pre-send wait."""
from __future__ import annotations

import dataclasses
import json
import multiprocessing
import os
import pathlib
import sqlite3
import tempfile
import threading
import unittest
import uuid
from concurrent.futures import ThreadPoolExecutor
from typing import Any
from unittest.mock import Mock, patch

if __package__:
    from . import test_pmev_gray_router as fixtures
else:
    import test_pmev_gray_router as fixtures

router = fixtures.router_mod
HEADERS = {**fixtures._AUTH, **fixtures.PMEV}
A, B, C = ("pmformal-" + digit * 64 for digit in "abc")
TOKEN = b"a" * 16
EXIT_WAITING, EXIT_SENDING = 21, 22


def _config(path: str) -> Any:
    return router.RouterConfig(
        db_path=path, public_l1=True, public_l1_wait_ms=3000, pool_id="one",
        primary_url="http://primary.invalid", beta_url="http://beta.invalid", beta_center_id="pilot-a",
        inbound_submit_token="host", primary_submit_token="old", beta_submit_token="new",
        terminal_token="terminal", primary_max_drafts=500, primary_drafts_per_minute=1000,
        primary_queue_stop=30,
    )


def _clock() -> Any:
    # Replace only the router's time module. Process barriers and SQLite lock
    # timeouts still use the real clock, even on a simulated clock rollback.
    clock = Mock()
    clock.time.return_value = 1_800_000_000.0
    clock.monotonic.return_value = 100.0
    clock.sleep.side_effect = AssertionError("unexpected wait")
    return clock


def _app(config: Any, store: Any, clock: Any, *, ready: bool = False) -> Any:
    sample = fixtures._offer()
    now_ms = int(clock.time() * 1000)
    sample.update(pool_id=config.pool_id, as_of_ms=now_ms, valid_until_ms=now_ms + 10_000, shared_free=1)
    if not ready:
        sample["formal_compute"] = {"members": 0, "free": 0}
    return fixtures._pilot(config, store, sample, Mock(window=(float("inf"), 0, 1000)))


def _publish_offer(app: Any, clock: Any, seconds: float) -> None:
    clock.monotonic.return_value += seconds
    clock.time.return_value += seconds
    app.pools.snapshot.return_value.update(
        as_of_ms=int(clock.time() * 1000), formal_compute={"members": 1, "free": 1},
    )


def _submit(app: Any, rid: str, **changes: Any) -> Any:
    return app.handle("POST", fixtures.LEAN, HEADERS, fixtures._body(rid, formal=True, **changes))


def _poll(app: Any, rid: str) -> Any:
    return app.handle("POST", fixtures.STATUS, fixtures._AUTH, json.dumps({"request_id": rid}).encode())


def _crash_in_trial(path: str, rid: str, gate: Any, on_send: bool) -> None:
    """Stop a spawned router without running any request or store cleanup."""
    config, clock = _config(path), _clock()
    store = router.RouteStore(path)
    app = _app(config, store, clock)

    def tick(seconds: float) -> None:
        if not on_send:
            os._exit(EXIT_WAITING)
        _publish_offer(app, clock, seconds)

    def lose_reply(**kwargs: Any) -> None:
        if not on_send or not clock.sleep.called or kwargs["url"] != config.beta_url + fixtures._ADMIT:
            raise AssertionError("unexpected upstream send")
        os._exit(EXIT_SENDING)

    clock.sleep.side_effect = tick
    with patch.object(router, "time", clock), patch.object(router, "forward_http", lose_reply):
        gate.wait(timeout=10)
        reply = _submit(app, rid)
        # Only the loser of the per-pool race may return normally.
        if on_send or reply.status != 503 or json.loads(reply.body)["uncommitted"] is not True:
            raise AssertionError(reply)
        store.close()


class FormalWaitTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.config = _config(str(pathlib.Path(tmp) / "routes.db"))
        self.clock = self.enterContext(patch.object(router, "time", _clock()))
        self.send = self.enterContext(patch.object(router, "forward_http", side_effect=fixtures._ack))
        self.store, self.peer = self.open_store(), self.open_store()
        self.app = _app(self.config, self.store, self.clock)
        self.off = dataclasses.replace(self.config, public_l1=False, public_l1_wait_ms=0)

    def open_store(self) -> Any:
        store = router.RouteStore(self.config.db_path)
        self.addCleanup(store.close)
        return store

    def unavailable(self, reply: Any, *, unsent: bool = False) -> None:
        self.assertEqual(reply.status, 503)
        self.assertIs(json.loads(reply.body)["uncommitted"], unsent)

    def durable_phase(self, rid: str) -> str:
        # RouteStore.get may itself expire a wait, hiding a missed recovery.
        return self.peer._conn.execute(
            "SELECT phase FROM beta_routes WHERE request_id=?", (rid,),
        ).fetchone()[0]

    def wait_slots(self) -> list[tuple[str, str]]:
        return self.peer._conn.execute(
            "SELECT request_id,pool_id FROM route_waits ORDER BY request_id"
        ).fetchall()

    def crash(self, *ids: str, on_send: bool = False) -> list[int]:
        ctx = multiprocessing.get_context("spawn")
        gate = ctx.Barrier(len(ids))
        procs = [ctx.Process(target=_crash_in_trial, args=(self.config.db_path, rid, gate, on_send))
                 for rid in ids]
        try:
            for proc in procs:
                proc.start()
            for proc in procs:
                proc.join(timeout=15)
                self.assertFalse(proc.is_alive(), "router stalled during send claim")
            return [proc.exitcode for proc in procs]
        finally:
            for proc in procs:
                if proc.is_alive():
                    proc.kill()
                    proc.join()
                proc.close()

    def claim(self, rid: str, *, pool: str = "one") -> Any:
        payload = json.loads(fixtures._body(rid, formal=True))
        binding = router._binding(fixtures.LEAN, "pmev", payload, False)
        target = self.config.target("beta_lean")
        route, held = self.store.claim(
            rid, binding, payload["request"], lambda db, now: (target, "waiting", pool, "trial"),
            self.config.target("primary"),
            wait_token=TOKEN, wait_deadline=self.clock.monotonic() + 3,
        )
        self.assertTrue(held)
        self.assertTrue(route.matches(target))
        self.assertRegex(route.generation, r"^[0-9a-f]{32}$")
        self.assertEqual((route.phase, route.binding, route.pool_id, route.envelope, route.lane),
                         ("waiting", binding, pool, router._envelope_hash(payload["request"]), "trial"))
        self.assertEqual(self.peer._conn.execute(
            "SELECT generation FROM route_waits WHERE request_id=?", (rid,),
        ).fetchone(), (route.generation,))
        self.assertEqual(self.peer.get(rid), route)
        return route

    def test_same_pool_across_processes_one_waiter_then_crash_and_restart(self) -> None:
        codes = self.crash(A, B)
        self.assertCountEqual(codes, [EXIT_WAITING, 0])
        winner = (A, B)[codes.index(EXIT_WAITING)]
        loser = (A, B)[codes.index(0)]
        self.assertEqual(self.store.get(winner).phase, "waiting")
        self.assertEqual(self.store.get(loser).phase, "unsent")
        self.assertEqual(self.wait_slots(), [(winner, "one")])
        self.claim(C, pool="two")
        self.assertEqual(self.peer.get(winner).phase, "waiting")
        self.clock.monotonic.return_value += 3
        reopened = self.open_store()
        self.assertEqual(self.durable_phase(winner), "unsent")
        self.assertEqual(self.wait_slots(), [])
        off = _app(self.off, reopened, self.clock, ready=True)
        for rid in (winner, loser):
            self.unavailable(_poll(off, rid), unsent=True)
            self.unavailable(_submit(self.app, rid), unsent=True)
            self.assertEqual(self.peer.get(rid).phase, "unsent")
        self.send.assert_not_called()

    def test_crash_while_sending_never_releases_pending_or_changes_origin(self) -> None:
        self.assertEqual(self.crash(A, on_send=True), [EXIT_SENDING])
        pending = self.peer.get(A)
        self.assertEqual(pending.phase, "pending")
        self.assertTrue(pending.matches(self.config.target("beta_lean")))
        self.assertTrue(pending.generation)
        self.assertEqual(self.wait_slots(), [])
        self.clock.monotonic.return_value += 3600
        self.clock.time.return_value += 3600
        cfg = dataclasses.replace(self.off, beta_url="http://other.invalid",
                                  beta_center_id="pilot-b", pool_id="two")
        app = _app(cfg, self.open_store(), self.clock, ready=True)
        self.unavailable(_submit(app, A))
        self.unavailable(_poll(app, A))
        self.unavailable(_submit(self.app, A))
        self.send.assert_not_called()
        app.pools.auth_header.assert_not_called()
        self.assertEqual(self.peer.get(A), pending)
        cfg = dataclasses.replace(cfg, status_targets=((self.config.target("beta_lean"), "reader"),))
        granted = _app(cfg, self.peer, self.clock)
        self.send.return_value = router.UpstreamReply(404, b'{"error":"not_found"}')
        self.send.side_effect = None
        self.unavailable(_poll(granted, A))
        self.unavailable(_submit(granted, A))
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + fixtures.STATUS)
        self.assertEqual(self.send.call_args.kwargs["auth_header"], "Bearer reader")
        granted.pools.auth_header.assert_not_called()
        self.assertEqual(self.peer.get(A), pending)
        self.claim(B)  # A committed send no longer holds the pre-send slot.

    def test_reentry_and_status_during_wait_are_local_even_with_switch_off(self) -> None:
        peer = _app(self.off, self.peer, self.clock, ready=True)

        def during_wait(seconds: float) -> None:
            row = self.peer._conn.execute(
                "SELECT phase,backend,origin,pool_id,lane,environment,binding,envelope "
                "FROM beta_routes JOIN route_waits USING(request_id,pool_id) WHERE request_id=?", (A,),
            ).fetchone()
            data = json.loads(fixtures._body(A, formal=True))
            self.assertEqual(row, (
                "retryable", "beta_lean", self.config.beta_url, "one", "trial", "lean436",
                router._binding(fixtures.LEAN, "pmev", data, False),
                router._envelope_hash(data["request"]),
            ))
            self.assertEqual(self.peer.get(A).phase, "waiting")
            for action in (_submit, _poll):
                reply = action(peer, A)
                self.unavailable(reply)
                self.assertEqual(json.loads(reply.body)["request_id"], A)
            self.assertEqual(_submit(peer, A, submitter_member_id="Bob").status, 409)
            self.send.assert_not_called()
            _publish_offer(self.app, self.clock, seconds)

        self.clock.sleep.side_effect = during_wait
        self.assertEqual(_submit(self.app, A).status, 200)
        self.clock.sleep.assert_called_once()
        self.send.assert_called_once()
        self.assertEqual(self.peer.get(A).phase, "accepted")
        self.assertEqual(self.wait_slots(), [])

    def test_primary_retryable_and_sync_resume_remain_independent_of_beta_wait(self) -> None:
        self.claim(A)
        delivery = "v4-" + "d" * 48
        approval = "pmreplan-" + "e" * 64 + "-0"
        cases = (
            (delivery, fixtures._AUTH, fixtures._sample_lean_body(delivery), "retryable"),
            (approval, {**fixtures._AUTH, **fixtures.RESUME},
             fixtures._approval_body(approval), "retryable_sync"),
        )
        self.send.side_effect = router.UpstreamUnreachableError("refused", uncommitted=True)
        for rid, headers, body, phase in cases:
            self.unavailable(self.app.handle("POST", fixtures.LEAN, headers, body))
            self.assertEqual(self.durable_phase(rid), phase)
        self.assertEqual(self.durable_phase(A), "retryable")
        self.assertEqual(self.wait_slots(), [(A, "one")])

        peer = _app(self.off, self.open_store(), self.clock, ready=True)
        self.unavailable(_poll(peer, A))
        self.unavailable(_poll(peer, delivery))
        self.assertEqual(_poll(peer, approval).status, 404)
        self.assertEqual(self.send.call_count, 2)
        self.clock.monotonic.return_value += 3
        self.unavailable(_poll(peer, A), unsent=True)
        self.assertEqual(self.wait_slots(), [])
        self.send.side_effect = fixtures._ack
        for rid, headers, body, phase in cases:
            route = self.store.get(rid)
            self.assertEqual((route.backend, route.phase), ("primary", phase))
            self.assertEqual(peer.handle("POST", fixtures.LEAN, headers, body).status, 200)
            self.assertEqual(self.store.get(rid).phase, "accepted")
        self.assertEqual([call.kwargs["url"] for call in self.send.call_args_list],
                         [self.config.primary_url + fixtures.LEAN] * 4)

    def test_beta_retryable_without_matching_wait_marker_cannot_be_promoted_or_expired(self) -> None:
        owner = self.claim(A)
        # Simulate an incomplete journal. A new request owns this pool's slot.
        self.peer._conn.execute("DELETE FROM route_waits WHERE request_id=?", (A,))
        self.claim(B)
        self.assertEqual(self.wait_slots(), [(B, "one")])
        peer = _app(self.config, self.peer, self.clock, ready=True)
        self.assertEqual(self.peer.get(A).phase, "retryable")
        ready = Mock(return_value=True)
        route, won = self.store.resolve_wait(A, owner, wait_token=TOKEN, ready=ready)
        self.assertFalse(won)
        self.assertEqual(route.phase, "retryable")
        ready.assert_not_called()
        self.unavailable(_submit(peer, A))
        self.clock.monotonic.return_value += 3
        self.unavailable(_poll(peer, B), unsent=True)
        self.unavailable(_poll(peer, A))
        self.assertEqual(self.durable_phase(A), "retryable")
        self.send.assert_not_called()

    def test_stale_slot_cannot_release_another_generation_or_block_other_expiry(self) -> None:
        stale = self.claim(A)
        other = self.claim(B, pool="two")
        current = dataclasses.replace(stale, generation=uuid.uuid4().hex, phase="retryable")
        self.peer._conn.execute(
            "UPDATE beta_routes SET generation=? WHERE request_id=?", (current.generation, A),
        )
        self.assertEqual(self.peer.get(A), current)
        ready = Mock(return_value=True)
        self.assertEqual(self.store.resolve_wait(A, stale, wait_token=TOKEN, ready=ready),
                         (current, False))
        ready.assert_not_called()
        self.clock.monotonic.return_value += 3
        reopened = self.open_store()
        self.assertEqual(self.durable_phase(A), "retryable")
        self.assertEqual(self.durable_phase(B), "unsent")
        self.assertEqual(self.peer._conn.execute(
            "SELECT request_id,pool_id,generation FROM route_waits"
        ).fetchall(), [(A, "one", stale.generation)])
        self.assertEqual(reopened.get(A), current)
        self.assertEqual(reopened.get(B), dataclasses.replace(other, phase="unsent"))
        self.unavailable(_poll(self.app, A))
        self.send.assert_not_called()

    def test_orphan_slot_blocks_new_claim_before_sampling_or_sending(self) -> None:
        self.claim(A)
        # Simulate a slot for B without a route, leaving the route guard intact.
        self.peer._conn.execute("UPDATE route_waits SET request_id=? WHERE request_id=?", (B, A))
        disabled = dataclasses.replace(self.config, public_l1_wait_ms=0)
        for cfg, ready in ((self.config, True), (self.config, False), (disabled, True)):
            with self.subTest(wait=cfg.public_l1_wait_ms, ready=ready):
                app = _app(cfg, self.store, self.clock, ready=ready)
                with self.assertLogs(router.LOG, level="ERROR"):
                    reply = _submit(app, B)
                self.unavailable(reply)
                self.assertEqual(json.loads(reply.body)["error"], "route_store_unavailable")
                self.assertIsNone(self.peer.get(B))
                self.assertEqual(self.wait_slots(), [(B, "one")])
                app.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_legacy_wait_without_generation_can_only_expire(self) -> None:
        owner = self.claim(A)
        self.peer._conn.execute("ALTER TABLE route_waits DROP COLUMN generation")
        self.peer._conn.execute(
            "UPDATE beta_routes SET generation=NULL,center_id=NULL WHERE request_id=?", (A,),
        )
        reopened = self.open_store()
        legacy = dataclasses.replace(owner, generation=None, center_id=None)
        self.assertEqual(reopened.get(A), legacy)
        self.assertEqual(self.peer._conn.execute(
            "SELECT generation FROM route_waits WHERE request_id=?", (A,),
        ).fetchone(), (None,))
        ready = Mock(return_value=True)
        for check in (ready, None):
            self.assertEqual(reopened.resolve_wait(A, legacy, wait_token=TOKEN, ready=check),
                             (legacy, False))
        ready.assert_not_called()
        self.clock.time.return_value += 3
        again = self.open_store()
        self.assertEqual(self.durable_phase(A), "unsent")
        self.assertEqual(self.wait_slots(), [])
        self.assertEqual(again.get(A), dataclasses.replace(legacy, phase="unsent"))

    def test_early_status_does_not_reserve_trial_id_on_primary(self) -> None:
        self.unavailable(_poll(self.app, A))
        self.assertIsNone(self.peer.get(A))
        self.assertEqual(self.wait_slots(), [])
        self.send.assert_not_called()
        self.clock.sleep.assert_not_called()
        peer = _app(self.config, self.peer, self.clock)
        self.clock.sleep.side_effect = lambda seconds: _publish_offer(peer, self.clock, seconds)
        self.assertEqual(_submit(peer, A).status, 200)
        self.clock.sleep.assert_called_once()
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + fixtures._ADMIT)
        self.assertEqual(self.store.get(A).phase, "accepted")

    def test_wrong_token_cannot_promote_or_cancel_and_old_owner_cannot_revoke_pending(self) -> None:
        owner = self.claim(A)
        ready = Mock(return_value=True)
        for check in (ready, None):
            self.assertEqual(self.peer.resolve_wait(A, owner, wait_token=b"b" * 16, ready=check),
                             (owner, False))
        ready.assert_not_called()
        pending, won = self.store.resolve_wait(A, owner, wait_token=TOKEN, ready=ready)
        self.assertTrue(won)
        self.assertEqual(pending, dataclasses.replace(owner, phase="pending"))
        self.clock.monotonic.return_value += 5
        for check in (ready, None):
            self.assertEqual(self.peer.resolve_wait(A, owner, wait_token=TOKEN, ready=check),
                             (pending, False))
        ready.assert_called_once()
        self.assertEqual(self.store.get(A).phase, "pending")

    def test_valid_token_cannot_promote_or_cancel_for_another_owner(self) -> None:
        owner = self.claim(A)
        ready = Mock(return_value=True)
        for field, value in (
            ("center_id", "pilot-b"), ("generation", uuid.uuid4().hex), ("phase", "pending"),
            ("origin", "http://other.invalid"), ("pool_id", "two"), ("lane", "auto"),
            ("binding", "a" * 64), ("envelope", "b" * 64), ("backend", "primary"),
        ):
            other = dataclasses.replace(owner, **{field: value})
            for check in (ready, None):
                with self.subTest(field=field, promote=check is not None):
                    self.assertEqual(self.peer.resolve_wait(A, other, wait_token=TOKEN, ready=check),
                                     (owner, False))
        ready.assert_not_called()
        self.assertEqual(self.wait_slots(), [(A, "one")])
        self.assertEqual(self.store.get(A), owner)

    def test_waiter_stops_when_another_generation_owns_the_slot(self) -> None:
        generation = uuid.uuid4().hex

        def replace_owner(seconds: float) -> None:
            _publish_offer(self.app, self.clock, seconds)
            with self.peer._conn as db:
                db.execute("BEGIN IMMEDIATE")
                db.execute("UPDATE beta_routes SET generation=? WHERE request_id=?", (generation, A))
                db.execute("UPDATE route_waits SET generation=? WHERE request_id=?", (generation, A))

        self.clock.sleep.side_effect = replace_owner
        self.unavailable(_submit(self.app, A))
        self.clock.sleep.assert_called_once()
        current = self.peer.get(A)
        self.assertEqual((current.phase, current.generation), ("waiting", generation))
        self.send.assert_not_called()

    def test_wait_expires_while_owner_is_acquiring_write_lock(self) -> None:
        owner = self.claim(A)
        trying = threading.Event()
        self.store._conn.set_trace_callback(
            lambda sql: trying.set() if sql == "BEGIN IMMEDIATE" else None
        )
        with ThreadPoolExecutor(max_workers=1) as pool:
            with self.peer._conn:
                self.peer._conn.execute("BEGIN IMMEDIATE")
                result = pool.submit(self.store.resolve_wait, A, owner, wait_token=TOKEN,
                                     ready=lambda now: True)
                self.assertTrue(trying.wait(timeout=5))
                self.clock.monotonic.return_value += 3
            route, won = result.result(timeout=5)
        self.assertFalse(won)
        self.assertEqual(route.phase, "unsent")
        self.assertEqual(self.peer.get(A).phase, "unsent")
        self.claim(B)

    def test_status_must_reread_if_owner_promotes_before_expiry_lock(self) -> None:
        owner = self.claim(A)
        peer = _app(self.off, self.peer, self.clock)
        promoted = []

        def before_lock(sql: str) -> None:
            # The poll has read "waiting" but has not acquired its write lock.
            # Let the other connection commit, then cross the old deadline.
            if sql == "BEGIN IMMEDIATE" and not promoted:
                promoted.append(self.store.resolve_wait(
                    A, owner, wait_token=TOKEN, ready=lambda now: True,
                ))
                self.clock.monotonic.return_value += 3

        self.peer._conn.set_trace_callback(before_lock)
        self.send.side_effect = router.UpstreamUnreachableError("offline", uncommitted=True)
        self.unavailable(_poll(peer, A))
        self.assertEqual(promoted, [(dataclasses.replace(owner, phase="pending"), True)])
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + fixtures.STATUS)
        self.assertEqual(self.durable_phase(A), "pending")

    def test_promoting_one_wait_does_not_sweep_another_pool_after_checking_the_clock(self) -> None:
        clock = self.clock.monotonic
        start = clock.return_value
        self.claim(B, pool="two")
        clock.return_value = start + 1
        owner = self.claim(A)

        def refreshed(now: float) -> bool:
            # B has expired, and A still has one millisecond left.
            clock.return_value = start + 3.999
            return True

        def slow_cleanup(sql: str) -> None:
            if "DELETE FROM route_waits" in sql and B in sql:
                clock.return_value = start + 4

        self.store._conn.set_trace_callback(slow_cleanup)
        current, claimed = self.store.resolve_wait(A, owner, wait_token=TOKEN, ready=refreshed)
        self.assertTrue(claimed)
        self.assertLess(clock.return_value, start + 4)
        self.assertEqual(current.phase, "pending")
        self.assertEqual(self.durable_phase(B), "retryable")
        self.assertEqual(self.peer.get(B).phase, "unsent")
        self.assertEqual(self.peer.get(A), current)

    def test_incomplete_wait_evidence_cannot_confirm_non_delivery_on_expiry(self) -> None:
        self.claim(A)
        self.claim(B, pool="two")
        self.peer._conn.execute("UPDATE beta_routes SET envelope=NULL WHERE request_id=?", (A,))
        self.peer._conn.execute("UPDATE route_waits SET token_hash=X'' WHERE request_id=?", (B,))
        self.clock.monotonic.return_value += 3
        self.open_store()
        for rid in (A, B):
            self.unavailable(_poll(self.app, rid))
            self.assertEqual(self.durable_phase(rid), "retryable")
        self.assertEqual(self.wait_slots(), [(A, "one"), (B, "two")])
        self.send.assert_not_called()

    def test_recheck_cannot_extend_or_cross_original_deadline(self) -> None:
        owner = self.claim(A)
        self.clock.monotonic.return_value += 2
        self.assertEqual(self.store.resolve_wait(
            A, owner, wait_token=TOKEN, ready=lambda now: False,
        ), (owner, False))

        def late_offer(now: float) -> bool:
            self.clock.monotonic.return_value += 1
            return True

        route, won = self.store.resolve_wait(A, owner, wait_token=TOKEN, ready=late_offer)
        self.assertFalse(won)
        self.assertEqual(route.phase, "unsent")
        self.assertEqual(self.durable_phase(A), "unsent")

    def test_clock_rollback_during_wait_expires_on_poll_or_reentry_and_fences_owner(self) -> None:
        for rid, clock, action in ((A, self.clock.time, _poll), (B, self.clock.monotonic, _submit)):
            with self.subTest(request=rid):
                owner = self.claim(rid)
                clock.return_value -= 1
                peer = _app(self.off, self.peer, self.clock, ready=True)
                self.unavailable(action(peer, rid), unsent=True)
                clock.return_value += 1
                route, won = self.store.resolve_wait(
                    rid, owner, wait_token=TOKEN, ready=lambda now: True,
                )
                self.assertFalse(won)
                self.assertEqual(route.phase, "unsent")
                self.unavailable(_submit(self.app, rid), unsent=True)
        self.send.assert_not_called()

    def test_failed_route_insert_rolls_back_slot(self) -> None:
        self.store._conn.execute(
            """CREATE TEMP TRIGGER skip_route BEFORE INSERT ON beta_routes
               BEGIN SELECT RAISE(IGNORE); END"""
        )
        with self.assertLogs(router.LOG, level="ERROR"):
            self.unavailable(_submit(self.app, A))
        self.assertEqual(self.wait_slots(), [])
        self.assertIsNone(self.peer.get(A))
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_failed_slot_delete_rolls_back_promotion(self) -> None:
        owner = self.claim(A)
        self.store._conn.execute(
            """CREATE TEMP TRIGGER skip_delete BEFORE DELETE ON route_waits
               BEGIN SELECT RAISE(IGNORE); END"""
        )
        with self.assertRaises(sqlite3.DatabaseError):
            self.store.resolve_wait(A, owner, wait_token=TOKEN, ready=lambda now: True)
        self.assertEqual(self.durable_phase(A), "retryable")
        self.assertEqual(self.wait_slots(), [(A, "one")])
        self.assertEqual(self.peer.get(A), owner)

    def test_failed_commit_cannot_authorize_send_or_report_unsent(self) -> None:
        def deny_commit(op: int, name: str, *args: Any) -> int:
            if op == sqlite3.SQLITE_TRANSACTION and name == "COMMIT":
                return sqlite3.SQLITE_DENY
            return sqlite3.SQLITE_OK

        def arm_failure(seconds: float) -> None:
            _publish_offer(self.app, self.clock, seconds)
            self.store._conn.set_authorizer(deny_commit)

        self.clock.sleep.side_effect = arm_failure
        with self.assertLogs(router.LOG, level="ERROR"):
            self.unavailable(_submit(self.app, A))
            self.assertEqual(self.durable_phase(A), "retryable")
            self.assertEqual(self.wait_slots(), [(A, "one")])
            self.assertEqual(self.peer.get(A).phase, "waiting")
            self.clock.monotonic.return_value += 3
            self.unavailable(_poll(self.app, A))
        self.assertEqual(self.durable_phase(A), "retryable")
        self.assertEqual(self.wait_slots(), [(A, "one")])
        # The independent reader can now durably expire the very same wait.
        self.unavailable(_poll(_app(self.off, self.peer, self.clock), A), unsent=True)
        self.send.assert_not_called()


if __name__ == "__main__":
    unittest.main()
