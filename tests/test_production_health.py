"""Offline production health contracts. Never contact GitHub or the public origin."""
import hashlib
import io
import json
from pathlib import Path
import shutil
import subprocess
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import patch

from scripts import check_production_health as health


def encoded(obj):
    return json.dumps(obj).encode()


@unittest.skipUnless(shutil.which("jq"), "jq is required for the offline traffic report")
class TrafficReportTests(unittest.TestCase):
    def report(self, *rows):
        script = Path(__file__).resolve().parents[1] / "deploy" / "mcp-traffic.jq"
        lines = "\n".join(row if isinstance(row, str) else json.dumps(row) for row in rows)
        result = subprocess.run(
            ["jq", "-Rn", "-f", str(script)], input=lines, text=True,
            capture_output=True, check=True, timeout=10,
        )
        self.assertNotIn("private-marker", result.stdout + result.stderr)
        return json.loads(result.stdout)

    def test_count_only_successful_post_bodies_for_compression_ratios(self):
        row = dict(pm_route="mcp", pm_method="POST", pm_accept="gzip",
                   pm_encoding="", status=200, size=80)
        report = self.report(
            row, dict(row, pm_encoding="gzip", size=20),
            dict(row, pm_accept="identity", size=100),
            dict(row, pm_encoding="private-marker", pm_accept="private-marker", size=50),
            dict(row, status=429), dict(row, status=304, size=0), dict(row, size=0),
            dict(row, pm_method="other"), dict(row, pm_route="tasks"),
            {"pm_route": "mcp", "pm_encoding": "", "size": 90, "status": 200},
            dict(row, size=-1), dict(row, status="private-marker"), '{"private-marker":',
        )
        self.assertEqual(report["post"], {"requests": 7, "bytes": 330})
        self.assertEqual(report["success_body"], {"requests": 4, "bytes": 250})
        self.assertEqual(report["unencoded_request_pct"], 50)
        self.assertEqual(report["unencoded_byte_pct"], 72)
        self.assertEqual(report["unknown_encoding"], {"requests": 1, "bytes": 50})
        self.assertEqual(report["by_accept"]["gzip"]["unencoded"]["bytes"], 80)
        self.assertEqual(report["by_accept"]["identity"]["success_body"]["requests"], 1)
        self.assertEqual(report["by_accept"]["unknown"]["success_body"]["bytes"], 50)
        self.assertEqual(report["invalid_lines"], 3)
        for key in ("unknown_method", "other_method", "not_modified", "rate_limited"):
            self.assertEqual(report[key], 1, key)

    def test_no_samples_does_not_claim_zero_unencoded_traffic(self):
        report = self.report()
        self.assertIsNone(report["unencoded_request_pct"])
        self.assertIsNone(report["unencoded_byte_pct"])


class HealthTests(unittest.TestCase):
    def setUp(self):
        origin = patch.dict('os.environ', {'PROOFMESH_PRODUCTION_ORIGIN': 'https://production.example.invalid'})
        origin.start()
        self.addCleanup(origin.stop)
        self.receipt = {
            "version": "4.4.0", "engine": "a" * 40, "client_version": "4.2.1",
            "channel": "b" * 40, "web_sha256": "c" * 64,
        }
        self.tag = "v4.4.0"
        self.commit = "a" * 40
        body = b"fixture zipapp"
        digest = hashlib.sha256(body).hexdigest()
        self.bundle = {
            "client_version": "4.2.1",
            "files": {"client.pyz": {"sha256": digest, "size": len(body)}},
        }
        self.responses = {
            "/api/runtime": (200, "application/json", encoded({"version": "4.4.0", "commit": self.commit})),
            "/api/cluster/live?public=1": (200, "application/json",
                                           encoded({"online": {"verifiers": {}, "total_nodes": 0}})),
            "/client/v3/client-bundle.json": (200, "application/json", encoded(self.bundle)),
            "/client/v3/client.pyz": (200, "application/octet-stream", body),
            "/client/v3/client.pyz.sha256": (200, "text/plain", (digest + "\n").encode()),
            "/": (200, "text/html", b'<script src="/assets/app-QbyA-def.js"></script>'
                                    b'<link rel="stylesheet" href="./assets/app-abcD1234.css">'),
            "/assets/app-QbyA-def.js": (200, "text/javascript", b"export default 1"),
            "/assets/app-abcD1234.css": (200, "text/css", b"body{}"),
            health.MISSING: (404, "text/plain", b""),
        }
        self.post_responses = {
            health.RETIRED_HEARTBEAT: (
                404,
                "application/json",
                "pm-test-1",
                encoded({"error": "route_retired", "message": "The built-in verifier has retired."}),
            ),
        }

    def github(self, *args):
        if args[0] == "release":
            self.assertEqual(args[1:3], ("download", self.tag))
            self.assertIn("release.json", args)
            return encoded(self.receipt)
        self.assertEqual(args[:3], ("api", "--hostname", "github.com"))
        return encoded({
            "repos/ProofMesh-org/ProofMesh/releases/latest": {"tag_name": self.tag, "target_commitish": "main"},
            "repos/ProofMesh-org/ProofMesh/commits/refs/tags/v4.4.0": {"sha": self.commit},
            "repos/ProofMesh-org/ProofMesh/commits/refs/tags/v4.3.1": {"sha": self.commit},
            "repos/ProofMesh-org/proofmesh-client/contents/client-bundle.json?ref=" + "b" * 40: self.bundle,
        }[args[3]])

    def run_check(self, expected=1):
        output = io.StringIO()
        with patch.object(health, "gh", self.github), patch.object(health, "fetch", self.responses.__getitem__), \
                patch.object(health, "post_json", lambda path, payload=b"{}": self.post_responses[path]), \
                redirect_stdout(output), redirect_stderr(output):
            self.assertEqual(health.main(), expected, output.getvalue())
        return output.getvalue()

    def test_origin_receipt_enforces_bootstrap_channel(self):
        self.receipt['production_origin'] = 'https://production.example.invalid'
        for channel in ("stable", "dev"):
            data = encoded({"commit": self.commit, "installer_origin": self.receipt["production_origin"],
                            "installer_channel": channel})
            self.responses["/api/web/bootstrap"] = (200, "application/json", data)
            if channel == "stable":
                self.run_check(0)
            else:
                self.assertIn("stable installer channel", self.run_check())
        with patch.dict('os.environ', {'PROOFMESH_PRODUCTION_ORIGIN': ''}):
            self.assertIn('PROOFMESH_PRODUCTION_ORIGIN', self.run_check())

    def test_healthy_release_independent_of_main(self):
        self.assertNotIn("warning", self.run_check(0))

    def test_css_and_preload_cannot_replace_an_entry_script(self):
        css = b'<link rel="stylesheet" href="/assets/app-abcD1234.css">'
        preload = b'<link rel="modulepreload" href="/assets/app-QbyA-def.js">'
        for page in (css, preload, css + preload):
            with self.subTest(page=page):
                self.responses["/"] = (200, "text/html", page)
                self.assertIn("no hashed JS entry script", self.run_check())

    def test_modulepreload_cannot_mask_missing_entry_or_other_assets(self):
        preload = b'<link rel="modulepreload" href="/assets/vendor-11223344.js">'
        entry = b'<script type="module" src="/assets/main-44332211.js"></script>'
        self.responses["/assets/vendor-11223344.js"] = (200, "application/javascript", b"export {}")
        self.responses["/assets/main-44332211.js"] = (200, "text/javascript", b"export default 2")
        self.responses["/"] = (200, "text/html", preload + self.responses["/"][2] + entry)
        for path in ("/assets/main-44332211.js", "/assets/vendor-11223344.js", "/assets/app-abcD1234.css"):
            with self.subTest(path=path), patch.dict(self.responses, {path: (404, "text/plain", b"")}):
                self.assertIn(f"HTTP 404 at {path}", self.run_check())
        with patch.object(health, "MAX_ENTRY_ASSETS", 3):
            self.assertIn("too many hashed homepage assets", self.run_check())

    def test_tag_commit_and_receipt_must_match(self):
        self.commit = "d" * 40
        self.assertIn("tag", self.run_check())
        self.tag = "v4.4.0/invalid"
        self.assertIn("tag", self.run_check())

    def test_runtime_mismatch_and_bad_cluster(self):
        for change in ({"commit": "e" * 40}, {"version": "4.3.1"}):
            values = {"version": "4.4.0", "commit": self.commit, **change}
            self.responses["/api/runtime"] = (200, "application/json", encoded(values))
            self.assertIn("runtime", self.run_check())
        self.responses["/api/runtime"] = (200, "application/json", b"not-json-private")
        self.assertNotIn("not-json-private", self.run_check())
        self.responses["/api/runtime"] = (200, "application/json", encoded(
            {"version": "4.4.0", "commit": self.commit}))
        for online in (None, {}, {"total_nodes": True, "verifiers": {}}):
            self.responses["/api/cluster/live?public=1"] = (200, "application/json", encoded({"online": online}))
            self.assertIn("cluster", self.run_check())

    def test_client_must_match_pinned_channel_even_with_matching_sidecar(self):
        self.bundle["files"]["client.pyz"]["sha256"] = "0" * 64
        self.assertIn("digest", self.run_check())

    def test_bad_client_files_or_web_assets(self):
        for path, response in {
            "/client/v3/client.pyz": (200, "text/plain", b"modified"),
            "/client/v3/client.pyz.sha256": (200, "text/plain", b"bad checksum"),
            "/client/v3/client-bundle.json": (200, "application/json", encoded({**self.bundle, "channel": "dev"})),
            "/": (200, "text/html", b'<script src="https://elsewhere.invalid/assets/app-abcd1234.js"></script>'),
            "/assets/app-QbyA-def.js": (200, "text/html", b"<html>"),
            "/assets/app-abcD1234.css": (200, "text/css", b"<!doctype html>"),
            health.MISSING: (200, "text/html", b"<html>"),
        }.items():
            with self.subTest(path=path), patch.dict(self.responses, {path: response}):
                self.run_check()

    def test_spa_fallback_warns_only_before_44_without_manifest(self):
        self.responses[health.MISSING] = (200, "text/html", b"private")
        del self.receipt["web_sha256"]
        self.assertIn("404", self.run_check())
        self.tag = "v4.3.1"
        self.receipt["version"] = "4.3.1"
        self.responses["/api/runtime"] = (200, "application/json",
                                           encoded({"version": "4.3.1", "commit": self.commit}))
        self.assertIn("::warning::", self.run_check(0))
        self.receipt["web_sha256"] = "c" * 64
        self.assertIn("404", self.run_check())

    def test_transport_is_bounded_no_redirect_or_credentials(self):
        with patch.object(health.http.client, "HTTPSConnection") as connect, patch.object(health.time, "sleep"):
            conn = connect.return_value
            response = conn.getresponse.return_value
            response.headers.get.return_value = "identity"
            response.status = 302
            response.read.return_value = b"private"
            with self.assertRaises(health.HealthError):
                health.get("/")
            connect.assert_called_once_with("production.example.invalid", timeout=20)
            conn.request.assert_called_once_with("GET", "/", headers={"Accept-Encoding": "gzip"})
            response.status = 503
            with self.assertRaises(health.HealthError):
                health.get("/")
            self.assertEqual(conn.close.call_count, 4)

    def test_cluster_gzip_is_bounded_and_invalid_data_fails_closed(self):
        with patch.object(health.http.client, "HTTPSConnection") as connect, patch.object(health, "LIMIT", 64):
            response = connect.return_value.getresponse.return_value
            response.status = 200
            response.headers.get.return_value = "gzip"
            response.read.return_value = health.gzip.compress(b"ok")
            self.assertEqual(health.get("/"), b"ok")
            for data in (health.gzip.compress(b"x" * 65), b"not-gzip"):
                response.read.return_value = data
                with self.assertRaises(health.HealthError):
                    health.get("/")

    def test_retired_heartbeat_detects_caddy_401_drift_and_missing_request_id(self):
        cases = [
            ((401, "text/plain", "", b""), "HTTP 401 instead of 404"),
            ((404, "application/json", "", encoded({"error": "route_retired"})), "X-Request-Id"),
            ((404, "application/json", "caddy-1", encoded({"error": "route_retired"})), "X-Request-Id"),
            ((404, "application/json", "pm-1", encoded({"error": "route_not_taken_over"})), "route_retired"),
            ((404, "text/plain", "pm-1", b"private-non-json"), "invalid JSON"),
        ]
        for response, expected in cases:
            with self.subTest(response=response), patch.dict(
                self.post_responses, {health.RETIRED_HEARTBEAT: response}
            ):
                out = self.run_check()
                self.assertIn(expected, out)
                self.assertNotIn("private-non-json", out)

    def test_post_json_transport_is_bounded_and_unauthenticated(self):
        with patch.object(health.http.client, "HTTPSConnection") as connect, patch.object(health.time, "sleep"):
            conn = connect.return_value
            response = conn.getresponse.return_value
            response.headers.get.side_effect = lambda key, default="": {
                "Content-Encoding": "gzip",
                "X-Request-Id": "pm-abc-1",
            }.get(key, default)
            response.headers.get_content_type.return_value = "application/json"
            response.status = 404
            response.read.return_value = health.gzip.compress(encoded({"error": "route_retired"}))
            status, mime, request_id, data = health.post_json(health.RETIRED_HEARTBEAT, b"{}")
            self.assertEqual((status, mime, request_id), (404, "application/json", "pm-abc-1"))
            self.assertEqual(json.loads(data), {"error": "route_retired"})
            connect.assert_called_once_with("production.example.invalid", timeout=20)
            conn.request.assert_called_once_with(
                "POST",
                health.RETIRED_HEARTBEAT,
                body=b"{}",
                headers={"Accept-Encoding": "gzip", "Content-Type": "application/json"},
            )

    def test_github_timeout_redacts_output(self):
        error = subprocess.TimeoutExpired(["gh"], 25, output=b"private", stderr=b"private")
        with patch.object(health.subprocess, "run", side_effect=error) as run, patch.object(health.time, "sleep"):
            with self.assertRaises(health.HealthError) as caught:
                health.latest()
            self.assertNotIn("private", str(caught.exception))
            self.assertEqual(run.call_count, 3)


if __name__ == "__main__":
    unittest.main()
