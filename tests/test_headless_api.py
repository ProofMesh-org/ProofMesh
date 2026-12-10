"""Contract and smoke tests for headless ProofMesh Engine general-purpose APIs."""

import errno
import hashlib
import json
import tempfile
import threading
import unittest
import zipapp
from contextlib import chdir, closing
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError
from urllib.request import Request

from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import seed_demo
from proofmesh.host_drain import MAINTENANCE_ERROR, set_maintenance_state
from proofmesh.http_transport import build_opener
from proofmesh.import_gap import NoRedirect
from proofmesh.pg import temporary_schema
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


def _request(url, *, method="GET", headers=None, payload=None):
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    req_headers = dict(headers or {})
    if data is not None:
        req_headers.setdefault("Content-Type", "application/json")
    req = Request(url, data=data, headers=req_headers, method=method)
    opener = build_opener(NoRedirect)
    try:
        with opener.open(req, timeout=10) as resp:
            return resp.status, dict(resp.headers.items()), resp.read()
    except HTTPError as exc:
        return exc.code, dict(exc.headers.items()), exc.read()


class HeadlessApiContractTests(unittest.TestCase):
    def _start_server(self, *, token=None, public_dashboard=True,
                      cors_origins=None, client_artifacts_dir=None, metacognition=False, origin=None):
        schema_ctx = temporary_schema(prefix="pm_headless")
        dsn, schema = schema_ctx.__enter__()
        try:
            db = ProofMeshDB(dsn, lease_ttl=180, schema=schema)
            verifier = Verifier("mock")
            service = ProofMeshService(db, verifier, enable_metacognition=metacognition)
            seed_demo(service)
            httpd = ProofMeshHTTPServer(
                ("127.0.0.1", 0),
                service,
                token=token,
                public_dashboard=public_dashboard,
                cors_origins=cors_origins,
                client_artifacts_dir=client_artifacts_dir,
                origin=origin,
            )
            thread = threading.Thread(target=httpd.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
            thread.start()
            return schema_ctx, db, httpd, thread, f"http://127.0.0.1:{httpd.server_port}"
        except BaseException:
            schema_ctx.__exit__(None, None, None)
            raise

    def _stop_server(self, schema_ctx, db, httpd, thread):
        try:
            httpd.shutdown()
            thread.join(timeout=5)
            httpd.server_close()
            db.close()
        finally:
            schema_ctx.__exit__(None, None, None)

    def test_discovery_health_and_removed_frontend_routes(self):
        schema_ctx, db, httpd, thread, base = self._start_server(token="pm_test_secret", metacognition=True)
        try:
            # Public runtime discovery on / and /api/runtime
            for ep in ("/", "/api/runtime"):
                status, headers, raw = _request(base + ep)
                self.assertEqual(status, 200)
                self.assertIn("application/json", headers.get("Content-Type", ""))
                body = json.loads(raw)
                self.assertEqual(body["service"], "ProofMesh")
                self.assertEqual(body["api_mode"], "headless")
                self.assertEqual(body["database_backend"], "postgresql")
                self.assertTrue(body["metacognition"])
                self.assertTrue(body["auth_required"])
                self.assertFalse(body["client_artifacts_hosted"])
                self.assertIn("/mcp", body["endpoints"].values())
                self.assertIn("/api/cluster/live", body["endpoints"].values())

            # Public dashboard endpoints remain accessible without token
            for ep in ("/api/cluster/live", "/api/models/tiers", "/api/site-notices"):
                status, _, _ = _request(base + ep)
                self.assertEqual(status, 200, ep)

            # Protected endpoints reject missing auth and accept Bearer token
            status, _, _ = _request(base + "/api/health")
            self.assertEqual(status, 401)
            status, _, raw = _request(base + "/api/health", headers={"Authorization": "Bearer pm_test_secret"})
            self.assertEqual(status, 200)
            health = json.loads(raw)
            self.assertTrue(health["ok"])
            self.assertEqual(health["api_mode"], "headless")
            self.assertEqual(health["database_backend"], "postgresql")
            self.assertTrue(health["metacognition"])

            status, _, _ = _request(base + "/api/tasks")
            self.assertEqual(status, 401)
            status, _, raw = _request(base + "/api/tasks", headers={"Authorization": "Bearer pm_test_secret"})
            self.assertEqual(status, 200)
            self.assertGreaterEqual(len(json.loads(raw)), 1)

            # MCP over HTTP requires auth and works end-to-end
            mcp_init = {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}},
            }
            status, _, _ = _request(base + "/mcp", method="POST", payload=mcp_init)
            self.assertEqual(status, 401)
            status, _, raw = _request(
                base + "/mcp",
                method="POST",
                headers={"Authorization": "Bearer pm_test_secret"},
                payload=mcp_init,
            )
            self.assertEqual(status, 200)
            self.assertIn("serverInfo", json.loads(raw)["result"])

            # Legacy HTML and unconfigured client artifact routes return JSON 404
            for removed in ("/live", "/status", "/admin", "/join", "/join/form",
                            "/static/workbench/katex.min.js", "/install.sh", "/install.ps1",
                            "/client.pyz", "/client.pyz.sha256", "/client-bundle.json"):
                status, headers, raw = _request(base + removed)
                self.assertEqual(status, 404, removed)
                self.assertIn("application/json", headers.get("Content-Type", ""))
                self.assertIn("error", json.loads(raw))
        finally:
            self._stop_server(schema_ctx, db, httpd, thread)

    def test_private_dashboard_mode_blocks_anonymous_discovery(self):
        schema_ctx, db, httpd, thread, base = self._start_server(token="pm_priv_secret", public_dashboard=False)
        try:
            for ep in ("/", "/api/runtime", "/api/cluster/live"):
                status, _, _ = _request(base + ep)
                self.assertEqual(status, 401, ep)
            status, _, raw = _request(
                base + "/api/runtime",
                headers={"Authorization": "Bearer pm_priv_secret"},
            )
            self.assertEqual(status, 200)
            self.assertFalse(json.loads(raw)["public_dashboard"])
        finally:
            self._stop_server(schema_ctx, db, httpd, thread)

    def test_cors_preflight_and_headers(self):
        allowed_origin = "http://127.0.0.1:4173"
        schema_ctx, db, httpd, thread, base = self._start_server(
            token="pm_cors_secret", cors_origins=[allowed_origin]
        )
        try:
            # Preflight allowed origin
            status, headers, _ = _request(
                base + "/api/tasks",
                method="OPTIONS",
                headers={"Origin": allowed_origin},
            )
            self.assertEqual(status, 204)
            self.assertEqual(headers.get("Access-Control-Allow-Origin"), allowed_origin)
            self.assertEqual(headers.get("Access-Control-Allow-Credentials"), "true")

            # Preflight disallowed origin
            status, _, _ = _request(
                base + "/api/tasks",
                method="OPTIONS",
                headers={"Origin": "https://evil.example"},
            )
            self.assertEqual(status, 403)

            # Actual CORS GET with Bearer token
            status, headers, _ = _request(
                base + "/api/health",
                headers={"Origin": allowed_origin, "Authorization": "Bearer pm_cors_secret"},
            )
            self.assertEqual(status, 200)
            self.assertEqual(headers.get("Access-Control-Allow-Origin"), allowed_origin)
        finally:
            self._stop_server(schema_ctx, db, httpd, thread)

    def test_client_artifacts_follow_release_switch_and_rollback(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "client"
            source.mkdir()
            bundles = {}
            for release in ("previous", "new"):
                artifacts = root / release
                artifacts.mkdir()
                (source / "__main__.py").write_text(f"print({release!r})\n", encoding="utf-8")
                bundle = artifacts / "client.pyz"
                zipapp.create_archive(source, bundle)
                bundles[release] = bundle.read_bytes()
                digest = hashlib.sha256(bundles[release]).hexdigest() + "\n"
                (artifacts / "client.pyz.sha256").write_bytes(digest.encode("ascii"))

            current = root / "current"
            try:
                current.symlink_to("previous", target_is_directory=True)
            except NotImplementedError as exc:
                self.skipTest(f"directory symlinks unavailable: {exc}")
            except OSError as exc:
                if getattr(exc, "winerror", None) == 1314 or exc.errno in {errno.ENOSYS, errno.EOPNOTSUPP}:
                    self.skipTest(f"directory symlinks unavailable: {exc}")
                raise

            # A relative setting stays anchored at Host startup.
            with chdir(root):
                schema_ctx, db, httpd, thread, base = self._start_server(client_artifacts_dir="current")
            try:
                for step, release in enumerate(("previous", "new", "previous")):
                    with self.subTest(step=step, release=release):
                        if step:
                            current.unlink()
                            current.symlink_to(release, target_is_directory=True)
                        status, _, archive = _request(base + "/client.pyz")
                        self.assertEqual(status, 200)
                        self.assertEqual(archive, bundles[release])
                        status, _, digest = _request(base + "/client.pyz.sha256")
                        self.assertEqual(status, 200)
                        self.assertEqual(digest.decode("ascii"), hashlib.sha256(archive).hexdigest() + "\n")
            finally:
                self._stop_server(schema_ctx, db, httpd, thread)

    def test_optional_client_artifacts_dir_and_maintenance_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            artifacts = Path(tmp, "artifacts")
            artifacts.mkdir()
            origin = "https://proofmesh.example.test"
            shell_template = '#!/bin/sh\nhost="__ORIGIN__"\n'
            powershell_template = '$hostUrl = "__ORIGIN__"\n'
            (artifacts / "install.sh").write_text(shell_template, encoding="utf-8")

            source = Path(tmp, "client")
            source.mkdir()
            (source / "__main__.py").write_text('print("fixture client")\n', encoding="utf-8")
            bundle = artifacts / "client.pyz"
            zipapp.create_archive(source, bundle)
            bundle_bytes = bundle.read_bytes()
            # The Client bundle publishes a bare digest for both installers.
            checksum = hashlib.sha256(bundle_bytes).hexdigest() + "\n"
            (artifacts / "client.pyz.sha256").write_text(checksum, encoding="ascii", newline="\n")

            with patch.dict("os.environ", {
                "PROOFMESH_GITHUB_CLIENT_ID": "fixture",
                "PROOFMESH_GITHUB_CLIENT_SECRET": "fixture",
            }):
                schema_ctx, db, httpd, thread, base = self._start_server(
                    client_artifacts_dir=artifacts, origin=origin,
                )
            try:
                status, _, raw = _request(base + "/api/runtime")
                self.assertEqual(status, 200)
                self.assertTrue(json.loads(raw)["client_artifacts_hosted"])

                status, headers, raw = _request(base + "/install.ps1")
                self.assertEqual(status, 404)
                self.assertIn("application/json", headers.get("Content-Type", ""))
                self.assertIn("error", json.loads(raw))

                (artifacts / "install.ps1").write_text(powershell_template, encoding="utf-8")
                for name, template in (("install.sh", shell_template), ("install.ps1", powershell_template)):
                    with self.subTest(installer=name):
                        status, headers, raw = _request(f"{base}/{name}")
                        self.assertEqual(status, 200)
                        self.assertIn("text/plain", headers.get("Content-Type", ""))
                        self.assertEqual(raw.decode("utf-8"), template.replace("__ORIGIN__", origin))

                status, headers, downloaded_bundle = _request(base + "/client.pyz")
                self.assertEqual(status, 200)
                self.assertEqual(headers.get("Content-Type"), "application/octet-stream")
                self.assertEqual(downloaded_bundle, bundle_bytes)

                status, headers, raw = _request(base + "/client.pyz.sha256")
                self.assertEqual(status, 200)
                self.assertIn("text/plain", headers.get("Content-Type", ""))
                downloaded_hash = hashlib.sha256(downloaded_bundle).hexdigest()
                self.assertEqual(raw.decode("ascii"), downloaded_hash + "\n")

                manifest_url = base + "/client-bundle.json"
                status, headers, raw = _request(manifest_url)
                self.assertEqual(status, 404)
                self.assertIn("application/json", headers.get("Content-Type", ""))
                self.assertIn("error", json.loads(raw))

                manifest = {
                    "schema": 1,
                    "client_version": "2.15.0",
                    "contract": {"min": 1, "max": 1},
                    "files": {"client.pyz": {"sha256": downloaded_hash, "size": len(downloaded_bundle)}},
                }
                manifest_bytes = (json.dumps(manifest, indent=2) + "\n").encode("utf-8")
                (artifacts / "client-bundle.json").write_bytes(manifest_bytes)

                status, headers, raw = _request(manifest_url)
                self.assertEqual(status, 200)
                self.assertIn("application/json", headers.get("Content-Type", ""))
                self.assertEqual(raw, manifest_bytes)

                # Maintenance state (stored in PostgreSQL) returns JSON 503 even with Accept: text/html
                set_maintenance_state(db, True)
                try:
                    status, headers, raw = _request(base + "/", headers={"Accept": "text/html"})
                    self.assertEqual(status, 503)
                    self.assertIn("application/json", headers.get("Content-Type", ""))
                    self.assertEqual(json.loads(raw)["error"], MAINTENANCE_ERROR)
                finally:
                    set_maintenance_state(db, False)
                status, _, _ = _request(base + "/")
                self.assertEqual(status, 200)
            finally:
                self._stop_server(schema_ctx, db, httpd, thread)


if __name__ == "__main__":
    unittest.main()
