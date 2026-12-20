"""Unit tests for scripts/staging_smoke.py against an in-process HTTP fixture (#1006)."""
from __future__ import annotations

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import staging_smoke  # noqa: E402


def _make_server(overrides: dict[tuple[str, str], tuple[int, str, bytes, dict[str, str]]] | None = None):
    overrides = overrides or {}
    commit = "e4ad63ee984d61560c38bb5ef3741d96666f8d6b"
    web_commit = "0230a55af08860cea5db1e94d450d01d45dfa7a0"
    html = b'<!doctype html><script type="module" src="/assets/index-abc123.js"></script>'

    defaults: dict[tuple[str, str], tuple[int, str, bytes, dict[str, str]]] = {
        ("GET", "/api/runtime"): (
            200,
            "application/json; charset=utf-8",
            json.dumps(
                {
                    "service": "ProofMesh",
                    "version": "3.3.0",
                    "commit": commit,
                    "deployed_at": "2026-12-20T12:00:00Z",
                    "capabilities": [
                        "admin-control",
                        "health",
                        "live",
                        "mcp",
                        "notices",
                        "projects",
                        "runtime",
                        "tasks",
                        "tiers",
                        "verifiers",
                    ],
                    "endpoints": {"runtime": "/api/runtime", "web_bootstrap": "/api/web/bootstrap"},
                }
            ).encode(),
            {},
        ),
        ("GET", "/api/web/bootstrap"): (
            200,
            "application/json; charset=utf-8",
            json.dumps(
                {
                    "github_enabled": True,
                    "github_username": None,
                    "github_bound": False,
                    "version": "3.3.0",
                    "project_api": "v4",
                }
            ).encode(),
            {"Cache-Control": "no-store", "Vary": "Authorization, Cookie"},
        ),
        ("GET", "/api/cluster/live?public=1"): (
            200,
            "application/json; charset=utf-8",
            json.dumps({"online": {"verifiers": {"online_workers": 0}}}).encode(),
            {},
        ),
        ("GET", "/api/site-notices"): (
            200,
            "application/json; charset=utf-8",
            json.dumps({"notices": []}).encode(),
            {},
        ),
        ("GET", "/api/models/tiers"): (
            200,
            "application/json; charset=utf-8",
            json.dumps({"tiers": {"S": {}}}).encode(),
            {},
        ),
        ("GET", "/api/v4/projects"): (
            200,
            "application/json; charset=utf-8",
            json.dumps({"items": [], "next_after": None}).encode(),
            {},
        ),
        ("GET", "/api/health"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("GET", "/api/tasks"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("GET", "/api/leaderboard"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("GET", "/api/verifiers"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("GET", "/api/admin/overview"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("POST", "/mcp"): (401, "application/json", b'{"error":"bearer token required"}', {}),
        ("GET", "/api/__staging_smoke_unknown__"): (
            404,
            "application/json; charset=utf-8",
            b'{"error":"route_not_taken_over"}',
            {},
        ),
        ("GET", "/release.txt"): (200, "text/plain", f"{web_commit}\n".encode(), {}),
        ("GET", "/"): (200, "text/html; charset=utf-8", html, {}),
        ("GET", "/projects"): (200, "text/html; charset=utf-8", html, {}),
        ("GET", "/assets/index-abc123.js"): (
            200,
            "application/javascript; charset=utf-8",
            b"console.log('ok');",
            {},
        ),
    }
    routes = {**defaults, **overrides}

    class Handler(BaseHTTPRequestHandler):
        def _dispatch(self, method: str) -> None:
            entry = routes.get((method, self.path))
            if entry is None:
                self.send_response(404)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error":"route_not_taken_over"}')
                return
            status, ctype, body, extra = entry
            self.send_response(status)
            self.send_header("Content-Type", ctype)
            for k, v in extra.items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:  # noqa: N802
            self._dispatch("GET")

        def do_POST(self) -> None:  # noqa: N802
            length = int(self.headers.get("Content-Length", "0"))
            if length:
                self.rfile.read(length)
            self._dispatch("POST")

        def log_message(self, format: str, *args: object) -> None:  # noqa: A002
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://127.0.0.1:{server.server_port}"


def test_staging_smoke_passes_full_anonymous_matrix_with_readiness_warnings():
    server, base = _make_server()
    try:
        report = staging_smoke.run_smoke(
            base,
            expect_commit="e4ad63ee984d61560c38bb5ef3741d96666f8d6b",
            expect_web_commit="0230a55af088",
        )
        assert not report.failures
        assert len(report.warnings) == 2  # empty public projects + 0 online verifiers
        assert any("GET /api/verifiers" in item for item in report.passed)
        assert any("GET /api/admin/overview" in item for item in report.passed)
        assert any("GET /api/web/bootstrap" in item for item in report.passed)
        assert any("/assets/index-abc123.js" in item for item in report.passed)
    finally:
        server.shutdown()


def test_staging_smoke_catches_404_regressions_on_verifiers_admin_and_bootstrap():
    server, base = _make_server(
        {
            ("GET", "/api/verifiers"): (404, "application/json", b'{"error":"route_not_taken_over"}', {}),
            ("GET", "/api/admin/overview"): (404, "application/json", b'{"error":"route_not_taken_over"}', {}),
            ("GET", "/api/web/bootstrap"): (404, "application/json", b'{"error":"route_not_taken_over"}', {}),
        }
    )
    try:
        report = staging_smoke.run_smoke(base, skip_web=True)
        failed_text = "\n".join(report.failures)
        assert "GET /api/verifiers" in failed_text
        assert "GET /api/admin/overview" in failed_text
        assert "GET /api/web/bootstrap" in failed_text
    finally:
        server.shutdown()


def test_staging_smoke_rejects_html_on_unknown_api_and_commit_mismatch():
    server, base = _make_server(
        {
            ("GET", "/api/__staging_smoke_unknown__"): (200, "text/html", b"<html>SPA</html>", {}),
        }
    )
    try:
        report = staging_smoke.run_smoke(
            base,
            expect_commit="0000000000000000000000000000000000000000",
            min_online_verifiers=1,
            min_public_projects=1,
            skip_web=True,
        )
        failed_text = "\n".join(report.failures)
        assert "commit mismatch" in failed_text
        assert "GET /api/__staging_smoke_unknown__" in failed_text
        assert "readiness.verifiers" in failed_text
        assert "readiness.projects" in failed_text
    finally:
        server.shutdown()
