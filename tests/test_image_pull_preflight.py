"""Offline verifier image preflight tests."""

import contextlib
import io
import json
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import check_image_pull as app

ROOT = Path(__file__).resolve().parents[1]


class FakeResponse(io.BytesIO):
    headers = {}


class ProbeContract(unittest.TestCase):
    def test_requested_architecture(self):
        references = []

        def fake_manifest(registry, repo, ref, token, timeout):
            references.append(ref)
            if len(references) == 1:
                entries = [
                    {"digest": arch, "platform": {"architecture": arch, "os": "linux"}}
                    for arch in ("amd64", "arm64")
                ]
                return {"manifests": entries}, ""
            return {"layers": [{"digest": "abc", "size": 4096}]}, ""

        with (
            patch.object(app, "local_arch", return_value="amd64"),
            patch.object(app, "fetch_token", return_value="fixture"),
            patch.object(app, "fetch_manifest", side_effect=fake_manifest),
            patch.object(app, "probe_throughput", return_value=(4096, 1)),
            contextlib.redirect_stdout(io.StringIO()) as output,
        ):
            result = app.main(["--platform", "arm64"])
        self.assertEqual(result, 0)
        self.assertEqual(references[-1], "arm64", output.getvalue())

    def test_tag_and_digest(self):
        self.assertEqual(app.parse_image("host:444/team/img:v3"), ("host:444", "team/img", "v3", None))
        self.assertEqual(app.parse_image("team/img@sha256:abc"), ("ghcr.io", "team/img", "latest", "sha256:abc"))

    def test_verdict_codes_and_digest_output(self):
        with (
            patch.object(app, "fetch_token", return_value="fixture"),
            patch.object(app, "fetch_manifest", return_value=({"layers": [{"digest":"abc", "size": 4096}]}, "")) as manifest,
            patch.object(app, "probe_throughput", side_effect=[(1, 2.0), (0, 0.0)]),
            contextlib.redirect_stdout(io.StringIO()) as output,
            contextlib.redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(app.main(["--platform", "linux/arm64", "--image", "team/img@sha256:abc"]), 1)
            self.assertIn("linux/arm64", output.getvalue())
            self.assertNotIn(":latest@", output.getvalue())
            self.assertEqual(manifest.call_args.args[2], "sha256:abc")
            self.assertEqual(app.main([]), 2)

    def test_invalid_budget_stops_before_io(self):
        with patch.object(app, "_open") as network, contextlib.redirect_stderr(io.StringIO()):
            for option in ("--timeout", "--max-estimate-minutes", "--probe-mb"):
                for invalid in ("nan", "inf", "-1", "0"):
                    with self.assertRaises(SystemExit) as error:
                        app.main([option, invalid])
                    self.assertEqual(error.exception.code, 2)
            network.assert_not_called()

    def test_missing_platform(self):
        with self.assertRaisesRegex(ValueError, "no linux/arm64"):
            app.resolve_platform({"manifests": []}, "", "registry", "repo", "fixture", 3, "arm64")

    def test_first_read_is_timed(self):
        now = [10.0]

        class Blob(FakeResponse):
            def read(self, n):
                now[0] += 5.0
                return super().read(n)

        with (
            patch.object(app, "_open", return_value=Blob(b"0123")),
            patch.object(app.time, "monotonic", side_effect=lambda: now[0]),
        ):
            count, elapsed = app.probe_throughput("registry", "repo", "fixture", "blob", 4, 7)
        self.assertEqual(count, 4)
        self.assertEqual(elapsed, 5.0)

    def test_timeout_applies_to_token(self):
        observed = []

        def fake_open(url, headers=None, timeout=30.0):
            observed.append(timeout)
            if "/token?" in url:
                return FakeResponse(json.dumps({"token": "fixture"}).encode())
            if "/manifests/" in url:
                return FakeResponse(b'{"layers":[{"size":4,"digest":"fixture"}]}')
            return FakeResponse(b"abcd")

        with (
            patch.object(app, "_open", side_effect=fake_open),
            patch.object(app, "probe_throughput", return_value=(4, 5.0)),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            app.main(["--timeout", "7"])
        self.assertEqual(observed[0], 7.0)

    def test_default_targets_compose_image(self):
        compose = (ROOT / "deploy/verifier/compose.yml").read_text(encoding="utf8")
        image = next(
            line.split("image:", 1)[1].strip()
            for line in compose.splitlines()
            if line.strip().startswith("image:")
        )
        self.assertEqual(app.DEFAULT_IMAGE, image)


if __name__ == "__main__":
    unittest.main(verbosity=2)
