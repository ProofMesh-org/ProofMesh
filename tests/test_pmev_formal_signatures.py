"""Public L1 signature limits apply only to the first routing decision."""
from __future__ import annotations

import dataclasses
import json
import pathlib
import tempfile
import unittest
from typing import Any
from unittest.mock import patch

if __package__:
    from . import test_pmev_formal_wait as wait
else:
    import test_pmev_formal_wait as wait

router, fixtures = wait.router, wait.fixtures
A, B = wait.A, wait.B
LIMIT = "α" * 8192  # 16,384 UTF-8 bytes, despite JSON escaping on the wire.
LARGE = LIMIT + "x"


class FormalSignatureTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.config = wait._config(str(pathlib.Path(tmp) / "routes.db"))
        self.clock = self.enterContext(patch.object(router, "time", wait._clock()))
        self.send = self.enterContext(
            patch.object(router, "forward_http", side_effect=fixtures._ack)
        )
        self.store = router.RouteStore(self.config.db_path)
        self.addCleanup(self.store.close)
        peer = router.RouteStore(self.config.db_path)
        self.addCleanup(peer.close)
        self.small = wait._app(self.config, self.store, self.clock, ready=True)
        expanded = dataclasses.replace(self.config, formal_signature_max_bytes=65_536)
        self.large = wait._app(expanded, peer, self.clock, ready=True)

    def unavailable(self, reply: Any, rid: str, *, unsent: bool) -> None:
        self.assertEqual(reply.status, 503)
        data = json.loads(reply.body)
        self.assertEqual(data["error"], "pmev_grayscale_unavailable")
        self.assertEqual(data["request_id"], rid)
        self.assertIs(data["uncommitted"], unsent)

    def _assert_rejected(self, app: Any, body: bytes, *, limit: int | None = None) -> None:
        payload = json.loads(body)
        rid = payload["request"]["request_id"]
        reads, sends = app.pools.snapshot.call_count, self.send.call_count
        reply = app.handle("POST", fixtures.LEAN, wait.HEADERS, body)
        self.assertEqual(reply.status, 400)
        error = json.loads(reply.body)
        self.assertEqual(error["error"], "invalid_request")
        self.assertEqual(error["request_id"], rid)
        self.assertIs(error["uncommitted"], True)
        self.assertIn("signature", error["detail"])
        if limit is not None:
            self.assertEqual(error["detail"], f"PMEV signature exceeds {limit} UTF-8 bytes")
        route = self.store.get(rid)
        self.assertEqual((route.backend, route.phase), ("beta_lean", "unsent"))
        self.assertEqual(route.binding, router._binding(fixtures.LEAN, "pmev", payload, False))
        self.assertEqual(app.pools.snapshot.call_count, reads)
        self.assertEqual(self.send.call_count, sends)

    def _block_admission(self, app: Any) -> None:
        # TEMP triggers must run on the connection handling this submission.
        db = app.store._conn
        db.execute("""CREATE TEMP TRIGGER reject_wait BEFORE INSERT ON route_waits
                      BEGIN SELECT RAISE(ABORT,'waiting'); END""")
        db.execute("""CREATE TEMP TRIGGER reject_pending BEFORE INSERT ON beta_routes
                      WHEN NEW.phase='pending' BEGIN SELECT RAISE(ABORT,'pending'); END""")

    def test_exact_config_values_only(self) -> None:
        key = "PMEV_FORMAL_SIGNATURE_MAX_BYTES"
        self.assertEqual(self.config.formal_signature_max_bytes, 16_384)
        for env, limit in (({}, 16_384), ({key: "16384"}, 16_384), ({key: "65536"}, 65_536)):
            with self.subTest(env=env), patch.object(router.os, "environ", env):
                self.assertEqual(router.RouterConfig.from_env().formal_signature_max_bytes, limit)
        for value in ("", " 65536", "16384 ", "016384", "+65536", "65_536", "32768", "65537",
                      "65536\n", "64KiB"):
            with self.subTest(value=value), patch.object(router.os, "environ", {key: value}):
                with self.assertRaises(ValueError):
                    router.RouterConfig.from_env()
        for value in (True, 16_384.0, "65536", 32_768):
            with self.subTest(value=value), self.assertRaises(ValueError):
                dataclasses.replace(self.config, formal_signature_max_bytes=value)

    def test_limits_count_utf8_bytes_per_signature_and_only_expand_single_signatures(self) -> None:
        cfg = dataclasses.replace(self.config, public_l1_wait_ms=0)
        default = wait._app(cfg, self.store, self.clock, ready=True)
        for i, (app, signatures, rejected_limit) in enumerate((
            (default, [LIMIT], None), (default, [LARGE], 16_384),
            (self.large, [LIMIT * 4], None), (self.large, [LIMIT * 4 + "x"], 65_536),
            (self.large, ["ok"] * 127 + [LIMIT], None), (self.large, ["ok", LARGE], 16_384),
            (self.large, [LARGE], None), (self.large, [LARGE, "ok"], 16_384),
            (self.large, [LIMIT, LIMIT], None),
        )):
            with self.subTest(case=i):
                rid = f"pmformal-{i:064x}"
                self.send.reset_mock()
                body = fixtures._body(rid, formal=True, signatures=signatures)
                if rejected_limit is not None:
                    self._assert_rejected(app, body, limit=rejected_limit)
                    continue
                self.assertEqual(app.handle("POST", fixtures.LEAN, wait.HEADERS, body).status, 200)
                self.send.assert_called_once()
                sent = self.send.call_args.kwargs
                self.assertEqual(sent["url"], self.config.beta_url + fixtures._ADMIT)
                self.assertEqual(sent["body"], body)
        self.clock.sleep.assert_not_called()

    def test_invalid_signature_lists_never_reach_admission(self) -> None:
        self._block_admission(self.large)
        invalid = (None, 1, "x", [], ["x"] * 129, [1], [True], [{}], [""], [" \t"], ["x", "a\0b"])
        for i, signatures in enumerate(invalid):
            with self.subTest(case=i):
                rid = f"pmformal-{i:064x}"
                invalid_body = fixtures._body(rid, formal=True, signatures=signatures)
                self._assert_rejected(self.large, invalid_body)
        body = json.loads(fixtures._body(B, formal=True))
        del body["signatures"]
        self._assert_rejected(self.large, json.dumps(body).encode())
        # An unpaired surrogate cannot even be bound to a canonical UTF-8 request.
        self.assertEqual(wait._submit(self.large, A, signatures=["\ud800"]).status, 400)
        self.assertIsNone(self.store.get(A))
        self.large.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_expanded_limit_does_not_admit_module_jobs(self) -> None:
        self._block_admission(self.large)
        for i, changes in enumerate(({"target_module": "Private"}, {"required_modules": ["M"]})):
            with self.subTest(changes=changes):
                rid = f"pmformal-{i:064x}"
                body = fixtures._body(rid, formal=True, signatures=[LARGE], **changes)
                self._assert_rejected(self.large, body, limit=16_384)
                rid = (A, B)[i]
                reply = wait._submit(self.large, rid, signatures=[LIMIT], **changes)
                self.unavailable(reply, rid, unsent=True)
                self.assertEqual(self.store.get(rid).phase, "unsent")
        self.large.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_oversize_skips_empty_pool_wait_and_cannot_revive_after_upgrade(self) -> None:
        self._block_admission(self.small)
        self.small.pools.snapshot.return_value["formal_compute"] = dict(members=0, free=0)
        body = fixtures._body(A, formal=True, signatures=[LARGE])
        self._assert_rejected(self.small, body, limit=16_384)
        before = self.store.get(A)
        self.assertEqual(self.store._conn.execute("SELECT * FROM route_waits").fetchall(), [])
        self.unavailable(wait._submit(self.large, A, signatures=[LARGE]), A, unsent=True)
        self.unavailable(wait._poll(self.large, A), A, unsent=True)
        self.assertEqual(wait._submit(self.large, A, signatures=[LIMIT]).status, 409)
        self.assertEqual(self.store.get(A), before)
        self.large.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_downgraded_peer_cannot_cancel_wait_or_reject_accepted_replay(self) -> None:
        self.large.pools.snapshot.return_value["formal_compute"] = dict(members=0, free=0)

        def during_wait(seconds: float) -> None:
            owner = self.store.get(A)
            self.assertEqual(owner.phase, "waiting")
            self.unavailable(wait._submit(self.small, A, signatures=[LARGE]), A, unsent=False)
            self.unavailable(wait._poll(self.small, A), A, unsent=False)
            self.assertEqual(wait._submit(self.small, A, signatures=[LIMIT]).status, 409)
            self.assertEqual(self.store.get(A), owner)
            self.send.assert_not_called()
            wait._publish_offer(self.large, self.clock, seconds)

        self.clock.sleep.side_effect = during_wait
        self.assertEqual(wait._submit(self.large, A, signatures=[LARGE]).status, 200)
        replay = wait._submit(self.small, A, signatures=[LARGE])
        self.assertEqual(replay.status, 200)
        self.assertEqual(json.loads(replay.body), {"request_id": A, "status": "replayed"})
        data = json.loads(fixtures._body(A, formal=True, signatures=[LARGE]))
        raw = json.dumps(data, ensure_ascii=False, sort_keys=True).encode()
        replay = self.small.handle("POST", fixtures.LEAN, wait.HEADERS, raw)
        self.assertEqual(replay.status, 200)
        self.assertEqual(json.loads(replay.body), {"request_id": A, "status": "replayed"})
        self.assertEqual(wait._submit(self.small, A, signatures=[LARGE + "x"]).status, 409)
        self.small.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_called_once()
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + fixtures._ADMIT)

    def test_lost_reply_or_bare_error_then_downgrade_and_404_keeps_pending(self) -> None:
        original = self.config.target("beta_lean")
        cfg = dataclasses.replace(
            self.config, pool_id="two", beta_url="http://other.invalid",
            beta_center_id="pilot-b", beta_submit_token="other",
        )
        rollback = wait._app(cfg, self.store, self.clock, ready=True)
        grant = dataclasses.replace(cfg, status_targets=((original, "reader"),))
        authorized = wait._app(grant, self.store, self.clock, ready=True)
        for i, (code, error) in enumerate((
            (None, None),
            (400, b'{"error":"invalid signatures"}'),
            (413, b'{"error":"invalid signatures"}'),
            (422, b'{"error":"invalid signatures"}'),
            # Identical direct-enqueue errors are inconclusive on admission.
            (400, b'{"error":"invalid_request"}'),
            (413, b'{"error":"payload_too_large"}'),
            (422, b'{"error":"scope_mismatch"}'),
        )):
            with self.subTest(code=code, error=error):
                rid = f"pmformal-{i:064x}"
                self.send.reset_mock()
                self.send.side_effect = [
                    router.UpstreamUnreachableError("lost", uncommitted=False) if code is None
                    else router.UpstreamReply(code, error, "application/json"),
                    router.UpstreamReply(404, b'{"error":"not_found"}'),
                ]
                first = wait._submit(self.large, rid, signatures=[LARGE])
                self.unavailable(first, rid, unsent=False)
                owner = self.store.get(rid)
                self.assertEqual((owner.phase, owner.lane, owner.pool_id),
                                 ("pending", "trial", "one"))
                self.assertTrue(owner.matches(original))
                self.assertTrue(owner.generation)
                self.unavailable(wait._submit(rollback, rid, signatures=[LARGE]), rid, unsent=False)
                self.unavailable(wait._poll(rollback, rid), rid, unsent=False)
                self.send.assert_called_once()
                self.assertEqual(self.store.get(rid), owner)
                self.unavailable(wait._poll(authorized, rid), rid, unsent=False)
                replay = wait._submit(authorized, rid, signatures=[LARGE])
                self.unavailable(replay, rid, unsent=False)
                self.assertEqual(self.store.get(rid), owner)
                self.assertEqual(self.send.call_count, 2)
                admit, poll = (call.kwargs for call in self.send.call_args_list)
                self.assertEqual(admit["url"], original.origin + fixtures._ADMIT)
                self.assertEqual(admit["auth_header"], "Bearer new")
                self.assertEqual(poll["url"], original.origin + fixtures.STATUS)
                self.assertEqual(poll["auth_header"], "Bearer reader")
                self.assertEqual(json.loads(poll["body"]), {"request_id": rid})
                self.assertNotIn("send_deadline", poll)
        for app in (rollback, authorized):
            app.pools.auth_header.assert_not_called()
            app.pools.snapshot.assert_not_called()

    def test_non_trial_explicit_lean_keeps_its_existing_route(self) -> None:
        for app in (self.small, self.large):
            for formal in (True, False):
                rid = f"ordinary-{app.config.formal_signature_max_bytes}-{formal}"
                with self.subTest(rid=rid):
                    self.send.reset_mock()
                    body = fixtures._body(rid, formal=formal, signatures=[LIMIT])
                    reply = app.handle("POST", fixtures.LEAN, wait.HEADERS, body)
                    self.assertEqual(reply.status, 200)
                    self.send.assert_called_once()
                    sent = self.send.call_args.kwargs
                    self.assertEqual(sent["url"], self.config.beta_url + fixtures.LEAN)
                    self.assertNotIn("send_deadline", sent)
                    oversized = fixtures._body(rid + "-over", formal=formal, signatures=[LARGE])
                    self._assert_rejected(app, oversized, limit=16_384)
            app.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()

    def test_signature_expansion_requires_both_entry_and_locked_limits(self) -> None:
        for rid, app, updated in ((A, self.large, self.config), (B, self.small, self.large.config)):
            with self.subTest(rid=rid):
                current = app.store._current

                def after_lock(request_id: str) -> Any:
                    self.assertTrue(app.store._conn.in_transaction)
                    app.config = updated
                    return current(request_id)

                with patch.object(app.store, "_current", side_effect=after_lock):
                    reply = wait._submit(app, rid, signatures=[LARGE])
                self.assertIs(app.config, updated)
                self.assertEqual(reply.status, 400)
                self.assertIn("16384", json.loads(reply.body)["detail"])
                self.unavailable(wait._poll(app, rid), rid, unsent=True)
                app.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_holder_rechecks_signature_limit_while_sampling_and_waiting(self) -> None:
        for read, stage in enumerate(("initial", "outside", "promotion"), 1):
            for i, sig in enumerate((LARGE, LIMIT)):
                with self.subTest(stage=stage, size=len(sig.encode())):
                    rid = f"pmformal-{read}{i:063x}"
                    app = wait._app(self.large.config, self.large.store, self.clock)
                    snapshot = app.pools.snapshot
                    current = app.store._current
                    locks: list[bool] = []

                    def after_lock(request_id: str) -> Any:
                        route = current(request_id)
                        if stage == "promotion" and len(locks) == 2:
                            # The unlocked check passed. Tighten before ready() captures
                            # its config so the identity guard cannot mask the size check.
                            self.assertTrue(app.store._conn.in_transaction)
                            self.assertEqual(route.phase, "waiting")
                            app.config = self.config
                        return route

                    def sample(pool: str) -> Any:
                        locks.append(app.store._conn.in_transaction)
                        if len(locks) == read:
                            if stage != "initial":
                                slot = self.store._conn.execute(
                                    "SELECT request_id FROM route_waits WHERE pool_id=?", (pool,),
                                ).fetchone()
                                self.assertEqual(slot, (rid,))
                            if stage == "promotion":
                                self.assertIs(app.config, self.config)
                            else:
                                app.config = self.config
                        return snapshot.return_value

                    snapshot.side_effect = sample
                    self.clock.sleep.side_effect = lambda dt: wait._publish_offer(app, self.clock, dt)
                    self.send.reset_mock()
                    with patch.object(app.store, "_current", side_effect=after_lock):
                        reply = wait._submit(app, rid, signatures=[sig])
                    self.assertEqual(locks[:read], [True, False, True][:read])
                    self.assertIs(app.config, self.config)
                    self.assertIsNone(self.store._conn.execute("SELECT 1 FROM route_waits").fetchone())
                    if sig == LARGE:
                        self.unavailable(reply, rid, unsent=True)
                        self.assertEqual(self.store.get(rid).phase, "unsent")
                        self.send.assert_not_called()
                    else:
                        self.assertEqual(reply.status, 200)
                        self.assertEqual(self.store.get(rid).phase, "accepted")
                        self.send.assert_called_once()
                        sent = self.send.call_args.kwargs
                        self.assertEqual(sent["url"], self.config.beta_url + fixtures._ADMIT)
                        self.assertEqual(json.loads(sent["body"])["signatures"], [sig])

    def test_expanded_signature_preserves_imports_and_original_wire_body(self) -> None:
        modules = [f"M{i}" for i in range(255)] + ["α" * 128]
        cases = ({}, {"allowed_imports": None}, {"allowed_imports": []},
                 {"allowed_imports": modules + modules, "target_module": None, "required_modules": []})
        for i, attrs in enumerate(cases):
            with self.subTest(case=i):
                rid = f"pmformal-{i:064x}"
                body = fixtures._body(rid, formal=True, signatures=[LIMIT * 4], **attrs)
                if i == len(cases) - 1:
                    body = body.ljust(2_621_440)
                self.send.reset_mock()
                reply = self.large.handle("POST", fixtures.LEAN, wait.HEADERS, body)
                self.assertEqual(reply.status, 200)
                self.send.assert_called_once()
                sent = self.send.call_args.kwargs
                self.assertEqual(sent["url"], self.config.beta_url + fixtures._ADMIT)
                self.assertEqual(sent["body"], body)
                self.assertEqual(self.store.get(rid).binding,
                                 router._binding(fixtures.LEAN, "pmev", json.loads(body), False))
        self.clock.sleep.assert_not_called()

    def test_expanded_signature_preserves_preflight_and_small_proof_boundaries(self) -> None:
        db = self.large.store._conn
        db.execute("""CREATE TEMP TRIGGER reject_wait BEFORE INSERT ON route_waits
                      BEGIN SELECT RAISE(ABORT,'waiting'); END""")
        db.execute("""CREATE TEMP TRIGGER reject_pending BEFORE INSERT ON beta_routes
                      WHEN NEW.phase='pending' BEGIN SELECT RAISE(ABORT,'pending'); END""")
        cases = (
            ("allowed_imports", [f"M{i}" for i in range(257)], "allowed_imports"),
            ("allowed_imports", ["α" * 128 + "x"], "allowed_imports"),
            ("allowed_imports", [["M"]], "allowed_imports"),
            ("allowed_imports", "M", "allowed_imports"),
            ("allowed_imports", {}, "allowed_imports"),
            ("target_module", "", "16384"),
            ("required_modules", None, "16384"),
            ("allow_sorry", 0, "16384"),
            ("bench_id", None, "16384"),
            ("bench_id", "lean4-other", "16384"),
            ("environment_id", " ", "16384"),
            ("source", "x" * (256 * 1024), "16384"),
            (None, None, "2621440"),
        )
        for i, (field, value, detail) in enumerate(cases):
            with self.subTest(case=i, field=field):
                rid = f"pmformal-{i:064x}"
                payload = json.loads(fixtures._body(rid, formal=True, signatures=[LIMIT * 4]))
                if field in ("bench_id", "environment_id"):
                    payload["request"][field] = value
                elif field is not None:
                    payload[field] = value
                body = json.dumps(payload).encode()
                if field is None:
                    body = body.ljust(2_621_441)
                reply = self.large.handle("POST", fixtures.LEAN, wait.HEADERS, body)
                self.assertEqual(reply.status, 400)
                error = json.loads(reply.body)
                self.assertEqual((error["error"], error["request_id"]), ("invalid_request", rid))
                self.assertIs(error["uncommitted"], True)
                self.assertIn(detail, error["detail"])
                self.unavailable(wait._poll(self.small, rid), rid, unsent=True)
        self.large.pools.snapshot.assert_not_called()
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()


if __name__ == "__main__":
    unittest.main()
