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

    def test_exact_config_values_only(self) -> None:
        key = "PMEV_FORMAL_SIGNATURE_MAX_BYTES"
        self.assertEqual(self.config.formal_signature_max_bytes, 16_384)
        for env, limit in (({}, 16_384), ({key: "16384"}, 16_384), ({key: "65536"}, 65_536)):
            with self.subTest(env=env), patch.object(router.os, "environ", env):
                self.assertEqual(router.RouterConfig.from_env().formal_signature_max_bytes, limit)
        for value in ("", " 65536", "16384 ", "016384", "+65536", "65_536", "32768", "65537"):
            with self.subTest(value=value), patch.object(router.os, "environ", {key: value}):
                with self.assertRaises(ValueError):
                    router.RouterConfig.from_env()
        for value in (16_384.0, "65536", 32_768):
            with self.subTest(value=value), self.assertRaises(ValueError):
                dataclasses.replace(self.config, formal_signature_max_bytes=value)

    def test_limits_count_utf8_bytes_per_signature_and_only_expand_single_signatures(self) -> None:
        cfg = dataclasses.replace(self.config, public_l1_wait_ms=0)
        default = wait._app(cfg, self.store, self.clock, ready=True)
        for i, (app, signatures, allowed) in enumerate((
            (default, [LIMIT], True), (default, [LARGE], False),
            (self.large, [LIMIT * 4], True), (self.large, [LIMIT * 4 + "x"], False),
            (self.large, ["ok"] * 127 + [LIMIT], True), (self.large, ["ok", LARGE], False),
        )):
            with self.subTest(case=i):
                rid = f"pmformal-{i:064x}"
                self.send.reset_mock()
                reply = wait._submit(app, rid, signatures=signatures)
                if allowed:
                    self.assertEqual(reply.status, 200)
                    self.send.assert_called_once()
                    sent = self.send.call_args.kwargs
                    self.assertEqual(sent["url"], self.config.beta_url + fixtures._ADMIT)
                    self.assertEqual(json.loads(sent["body"])["signatures"], signatures)
                else:
                    self.unavailable(reply, rid, unsent=True)
                    self.assertEqual(self.store.get(rid).phase, "unsent")
                    self.send.assert_not_called()
        self.clock.sleep.assert_not_called()

    def test_invalid_signature_lists_never_reach_admission(self) -> None:
        invalid = (None, "x", [], ["x"] * 129, [1], [""], [" \t"], ["x", "a\0b"])
        for i, signatures in enumerate(invalid):
            with self.subTest(case=i):
                rid = f"pmformal-{i:064x}"
                reply = wait._submit(self.large, rid, signatures=signatures)
                self.unavailable(reply, rid, unsent=True)
        body = json.loads(fixtures._body(B, formal=True))
        del body["signatures"]
        reply = self.large.handle("POST", fixtures.LEAN, wait.HEADERS, json.dumps(body).encode())
        self.unavailable(reply, B, unsent=True)
        # An unpaired surrogate cannot even be bound to a canonical UTF-8 request.
        self.assertEqual(wait._submit(self.large, A, signatures=["\ud800"]).status, 400)
        self.assertIsNone(self.store.get(A))
        self.send.assert_not_called()

    def test_expanded_limit_does_not_admit_module_jobs(self) -> None:
        for rid, changes in ((A, {"target_module": "Private"}), (B, {"required_modules": ["M"]})):
            reply = wait._submit(self.large, rid, signatures=[LARGE], **changes)
            self.unavailable(reply, rid, unsent=True)
        self.send.assert_not_called()

    def test_oversize_skips_empty_pool_wait_and_cannot_revive_after_upgrade(self) -> None:
        self.small.pools.snapshot.return_value["formal_compute"] = dict(members=0, free=0)
        self.unavailable(wait._submit(self.small, A, signatures=[LARGE]), A, unsent=True)
        self.assertEqual(self.store.get(A).phase, "unsent")
        self.assertEqual(self.store._conn.execute("SELECT * FROM route_waits").fetchall(), [])
        self.unavailable(wait._submit(self.large, A, signatures=[LARGE]), A, unsent=True)
        self.unavailable(wait._poll(self.large, A), A, unsent=True)
        self.assertEqual(wait._submit(self.large, A, signatures=[LIMIT]).status, 409)
        self.clock.sleep.assert_not_called()
        self.send.assert_not_called()

    def test_downgraded_peer_cannot_cancel_wait_or_reject_accepted_replay(self) -> None:
        self.large.pools.snapshot.return_value["formal_compute"] = dict(members=0, free=0)

        def during_wait(seconds: float) -> None:
            self.unavailable(wait._submit(self.small, A, signatures=[LARGE]), A, unsent=False)
            self.unavailable(wait._poll(self.small, A), A, unsent=False)
            self.assertEqual(self.store.get(A).phase, "waiting")
            self.send.assert_not_called()
            wait._publish_offer(self.large, self.clock, seconds)

        self.clock.sleep.side_effect = during_wait
        self.assertEqual(wait._submit(self.large, A, signatures=[LARGE]).status, 200)
        replay = wait._submit(self.small, A, signatures=[LARGE])
        self.assertEqual(replay.status, 200)
        self.assertEqual(json.loads(replay.body), {"request_id": A, "status": "replayed"})
        self.assertEqual(wait._submit(self.small, A, signatures=[LARGE + "x"]).status, 409)
        self.clock.sleep.assert_called_once()
        self.send.assert_called_once()

    def test_lost_reply_or_bare_error_then_downgrade_and_404_keeps_pending(self) -> None:
        cfg = dataclasses.replace(self.config, pool_id="two", beta_url="http://other.invalid")
        rollback = wait._app(cfg, self.store, self.clock, ready=True)
        for code in (None, 400, 413, 422):
            with self.subTest(code=code):
                rid = f"pmformal-{code or 0:064x}"
                self.send.reset_mock()
                self.send.side_effect = [
                    router.UpstreamUnreachableError("lost", uncommitted=False) if code is None
                    else router.UpstreamReply(code, b'{"error":"invalid signatures"}'),
                    router.UpstreamReply(404, b'{"error":"not_found"}'),
                ]
                first = wait._submit(self.large, rid, signatures=[LARGE])
                self.unavailable(first, rid, unsent=False)
                self.unavailable(wait._submit(rollback, rid, signatures=[LARGE]), rid, unsent=False)
                self.unavailable(wait._poll(rollback, rid), rid, unsent=False)
                self.unavailable(wait._submit(rollback, rid, signatures=[LARGE]), rid, unsent=False)
                self.assertEqual(self.store.get(rid).phase, "pending")
                urls = [call.kwargs["url"] for call in self.send.call_args_list]
                origin = self.config.beta_url
                self.assertEqual(urls, [origin + fixtures._ADMIT, origin + fixtures.STATUS])

    def test_non_trial_explicit_lean_keeps_its_existing_route(self) -> None:
        self.assertEqual(wait._submit(self.small, "ordinary", signatures=[LARGE]).status, 200)
        self.send.assert_called_once()
        self.assertEqual(self.send.call_args.kwargs["url"], self.config.beta_url + fixtures.LEAN)


if __name__ == "__main__":
    unittest.main()
