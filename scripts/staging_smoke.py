#!/usr/bin/env python3
"""Read-only anonymous staging smoke verifier for ProofMesh Host + Web (#1006).

Checks the public/anonymous HTTP contract matrix without requiring credentials:
  1. `/api/runtime` (version, commit, enabled capability groups)
  2. `/api/web/bootstrap` (no-store, version parity with runtime)
  3. Public anonymous 200 JSON endpoints (`/api/cluster/live?public=1`,
     `/api/site-notices`, `/api/models/tiers`, `/api/v4/projects`)
  4. Protected anonymous 401 JSON endpoints (`/api/health`, `/api/tasks`,
     `/api/leaderboard`, `POST /mcp`, `/api/verifiers`, `/api/admin/overview`)
     so missing capability wirings (404) or broken auth gates fail loudly
  5. Unknown `/api/*` paths return 404 JSON (`route_not_taken_over`), never HTML
  6. Frontend SPA entry points (`/release.txt`, `/`, `/projects`) and entry JS
     module bundle download
  7. Optional staging data readiness thresholds (warn by default, fail if > 0)
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from typing import Any

HEX_SHA_RE = re.compile(r"^[0-9a-fA-F]{7,40}$")
MODULE_SCRIPT_RE = re.compile(
    r'<script[^>]+type=["\']module["\'][^>]+src=["\']([^"\']+)["\']'
    r'|<script[^>]+src=["\']([^"\']+)["\'][^>]+type=["\']module["\']',
    re.IGNORECASE,
)


@dataclass
class HttpResult:
    status: int
    headers: dict[str, str]
    body: bytes

    def header(self, name: str) -> str:
        return self.headers.get(name.lower(), "")

    def json(self) -> Any:
        return json.loads(self.body.decode("utf-8"))


@dataclass
class SmokeReport:
    base: str
    passed: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    failures: list[str] = field(default_factory=list)

    def ok(self, label: str, detail: str = "") -> None:
        msg = f"{label}: {detail}" if detail else label
        self.passed.append(msg)
        print(f"  [OK]   {msg}")

    def warn(self, label: str, detail: str) -> None:
        msg = f"{label}: {detail}"
        self.warnings.append(msg)
        print(f"  [WARN] {msg}", file=sys.stderr)

    def fail(self, label: str, detail: str) -> None:
        msg = f"{label}: {detail}"
        self.failures.append(msg)
        print(f"  [FAIL] {msg}", file=sys.stderr)


def fetch(
    base: str,
    path: str,
    *,
    method: str = "GET",
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 15.0,
) -> HttpResult:
    url = urllib.parse.urljoin(base.rstrip("/") + "/", path.lstrip("/"))
    req_headers = {"User-Agent": "proofmesh-staging-smoke/1.0"}
    if headers:
        req_headers.update(headers)
    req = urllib.request.Request(url, data=body, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return HttpResult(
                status=resp.status,
                headers={k.lower(): v for k, v in resp.headers.items()},
                body=resp.read(),
            )
    except urllib.error.HTTPError as err:
        return HttpResult(
            status=err.code,
            headers={k.lower(): v for k, v in err.headers.items()},
            body=err.read(),
        )


def _check_json_status(
    report: SmokeReport,
    base: str,
    path: str,
    expected_status: int,
    *,
    method: str = "GET",
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
    timeout: float = 15.0,
) -> tuple[HttpResult | None, Any]:
    label = f"{method} {path}"
    try:
        res = fetch(
            base, path, method=method, body=body, headers=headers, timeout=timeout
        )
    except Exception as exc:  # noqa: BLE001
        report.fail(label, f"request error: {exc}")
        return None, None
    if res.status != expected_status:
        preview = res.body[:160].decode("utf-8", errors="replace").replace("\n", " ")
        report.fail(
            label,
            f"expected HTTP {expected_status}, got {res.status} "
            f"(content-type={res.header('content-type')!r}, body={preview!r})",
        )
        return res, None
    ctype = res.header("content-type").lower()
    if "application/json" not in ctype:
        report.fail(label, f"expected application/json, got {ctype!r}")
        return res, None
    try:
        payload = res.json()
    except Exception as exc:  # noqa: BLE001
        report.fail(label, f"invalid JSON payload: {exc}")
        return res, None
    return res, payload


def run_smoke(
    base: str,
    *,
    expect_commit: str | None = None,
    expect_web_commit: str | None = None,
    skip_web: bool = False,
    min_public_projects: int = 0,
    min_online_verifiers: int = 0,
    timeout: float = 15.0,
) -> SmokeReport:
    report = SmokeReport(base=base.rstrip("/"))
    print(f"==> ProofMesh staging smoke check: {report.base}")

    # 1. /api/runtime discovery & commit verification
    _, runtime = _check_json_status(report, report.base, "/api/runtime", 200, timeout=timeout)
    capabilities: set[str] = set()
    runtime_version: str | None = None
    if isinstance(runtime, dict):
        runtime_version = runtime.get("version")
        raw_caps = runtime.get("capabilities")
        if not isinstance(runtime_version, str) or not runtime_version:
            report.fail("GET /api/runtime", "missing non-empty version")
        elif not isinstance(raw_caps, list) or not all(isinstance(c, str) for c in raw_caps):
            report.fail("GET /api/runtime", f"invalid capabilities list: {raw_caps!r}")
        else:
            capabilities = set(raw_caps)
            actual_commit = runtime.get("commit")
            if expect_commit:
                want = expect_commit.strip().lower()
                got = actual_commit.lower() if isinstance(actual_commit, str) else ""
                if not got or not (got == want or got.startswith(want) or want.startswith(got)):
                    report.fail(
                        "GET /api/runtime",
                        f"commit mismatch: expected {want}, got {actual_commit!r}",
                    )
                else:
                    report.ok(
                        "GET /api/runtime",
                        f"version={runtime_version} commit={got[:12]} caps={len(capabilities)}",
                    )
            else:
                report.ok(
                    "GET /api/runtime",
                    f"version={runtime_version} commit={actual_commit} caps={len(capabilities)}",
                )
    elif runtime is not None:
        report.fail("GET /api/runtime", "expected JSON object")

    # 2. /api/web/bootstrap (when runtime group enabled)
    if not capabilities or "runtime" in capabilities:
        res, boot = _check_json_status(
            report, report.base, "/api/web/bootstrap", 200, timeout=timeout
        )
        if res is not None and isinstance(boot, dict):
            cc = res.header("cache-control").lower()
            if "no-store" not in cc:
                report.fail("GET /api/web/bootstrap", f"expected Cache-Control no-store, got {cc!r}")
            elif runtime_version and boot.get("version") != runtime_version:
                report.fail(
                    "GET /api/web/bootstrap",
                    f"version drift: bootstrap={boot.get('version')!r} vs runtime={runtime_version!r}",
                )
            elif not isinstance(boot.get("github_enabled"), bool):
                report.fail("GET /api/web/bootstrap", "missing boolean github_enabled")
            else:
                report.ok(
                    "GET /api/web/bootstrap",
                    f"200 no-store github_enabled={boot['github_enabled']} project_api={boot.get('project_api')}",
                )

    # 3. Public anonymous 200 JSON endpoints
    _, live = _check_json_status(
        report, report.base, "/api/cluster/live?public=1", 200, timeout=timeout
    )
    if isinstance(live, dict):
        online_workers = (
            live.get("online", {}).get("verifiers", {}).get("online_workers")
            if isinstance(live.get("online"), dict)
            else None
        )
        if not isinstance(online_workers, int):
            report.fail("GET /api/cluster/live?public=1", "missing online.verifiers.online_workers")
        else:
            report.ok(
                "GET /api/cluster/live?public=1",
                f"200 online_workers={online_workers}",
            )
            if online_workers < min_online_verifiers:
                report.fail(
                    "readiness.verifiers",
                    f"online_workers={online_workers} < min_online_verifiers={min_online_verifiers}",
                )
            elif online_workers == 0:
                report.warn("readiness.verifiers", "online_workers=0 (no active verifier workers)")

    _, notices = _check_json_status(report, report.base, "/api/site-notices", 200, timeout=timeout)
    if isinstance(notices, dict):
        if isinstance(notices.get("notices"), list):
            report.ok("GET /api/site-notices", f"200 notices={len(notices['notices'])}")
        else:
            report.fail("GET /api/site-notices", "missing notices list")

    _, tiers = _check_json_status(report, report.base, "/api/models/tiers", 200, timeout=timeout)
    if isinstance(tiers, dict):
        if isinstance(tiers.get("tiers"), dict):
            report.ok("GET /api/models/tiers", f"200 tiers={len(tiers['tiers'])}")
        else:
            report.fail("GET /api/models/tiers", "missing tiers object")

    if "projects" in capabilities:
        _, projects = _check_json_status(
            report, report.base, "/api/v4/projects", 200, timeout=timeout
        )
        if isinstance(projects, dict):
            items = projects.get("items")
            if not isinstance(items, list) or "next_after" not in projects:
                report.fail("GET /api/v4/projects", "expected {items: [...], next_after: ...}")
            else:
                report.ok("GET /api/v4/projects", f"200 public_projects={len(items)}")
                if len(items) < min_public_projects:
                    report.fail(
                        "readiness.projects",
                        f"public_projects={len(items)} < min_public_projects={min_public_projects}",
                    )
                elif len(items) == 0:
                    report.warn("readiness.projects", "public project directory is empty")

    # 4. Protected anonymous 401 JSON endpoints (proves capability routes are mounted & gated)
    auth_401_gets = ["/api/health", "/api/tasks", "/api/leaderboard"]
    if "verifiers" in capabilities:
        auth_401_gets.append("/api/verifiers")
    if "admin-control" in capabilities:
        auth_401_gets.append("/api/admin/overview")
    for path in auth_401_gets:
        _, payload = _check_json_status(report, report.base, path, 401, timeout=timeout)
        if payload is not None:
            report.ok(f"GET {path}", "401 JSON (wired & auth-gated)")

    if "mcp" in capabilities:
        _, mcp_err = _check_json_status(
            report,
            report.base,
            "/mcp",
            401,
            method="POST",
            body=b"{}",
            headers={"Content-Type": "application/json"},
            timeout=timeout,
        )
        if mcp_err is not None:
            report.ok("POST /mcp", "401 JSON (wired & auth-gated)")

    # 5. Unknown /api/* must return 404 JSON (never SPA HTML fallback)
    _, unknown = _check_json_status(
        report, report.base, "/api/__staging_smoke_unknown__", 404, timeout=timeout
    )
    if isinstance(unknown, dict):
        if unknown.get("error") == "route_not_taken_over":
            report.ok("GET /api/__staging_smoke_unknown__", "404 JSON route_not_taken_over")
        else:
            report.fail(
                "GET /api/__staging_smoke_unknown__",
                f"unexpected error payload: {unknown!r}",
            )

    # 6. Frontend SPA entrypoints + JS bundle check
    if not skip_web:
        _check_web_frontend(
            report,
            report.base,
            expect_web_commit=expect_web_commit,
            timeout=timeout,
        )

    print(
        f"==> Smoke summary: {len(report.passed)} passed, "
        f"{len(report.warnings)} warning(s), {len(report.failures)} failure(s)"
    )
    return report


def _check_web_frontend(
    report: SmokeReport,
    base: str,
    *,
    expect_web_commit: str | None,
    timeout: float,
) -> None:
    try:
        rel = fetch(base, "/release.txt", timeout=timeout)
    except Exception as exc:  # noqa: BLE001
        report.fail("GET /release.txt", f"request error: {exc}")
        return
    if rel.status != 200:
        report.fail("GET /release.txt", f"expected HTTP 200, got {rel.status}")
    else:
        sha = rel.body.decode("utf-8", errors="replace").strip()
        if not HEX_SHA_RE.match(sha):
            report.fail("GET /release.txt", f"expected hex SHA, got {sha!r}")
        elif expect_web_commit and not sha.lower().startswith(expect_web_commit.strip().lower()):
            report.fail(
                "GET /release.txt",
                f"web commit mismatch: expected {expect_web_commit}, got {sha}",
            )
        else:
            report.ok("GET /release.txt", f"200 web_commit={sha[:12]}")

    bundle_src: str | None = None
    for page in ("/", "/projects"):
        try:
            res = fetch(base, page, timeout=timeout)
        except Exception as exc:  # noqa: BLE001
            report.fail(f"GET {page}", f"request error: {exc}")
            continue
        ctype = res.header("content-type").lower()
        if res.status != 200 or "text/html" not in ctype:
            report.fail(f"GET {page}", f"expected 200 text/html, got {res.status} {ctype!r}")
            continue
        html = res.body.decode("utf-8", errors="replace")
        match = MODULE_SCRIPT_RE.search(html)
        if not match:
            report.fail(f"GET {page}", "missing <script type=\"module\" src=...>")
            continue
        src = match.group(1) or match.group(2)
        if bundle_src is None:
            bundle_src = src
        report.ok(f"GET {page}", f"200 text/html entry={src}")

    if bundle_src:
        try:
            asset = fetch(base, bundle_src, timeout=timeout)
        except Exception as exc:  # noqa: BLE001
            report.fail(f"GET {bundle_src}", f"request error: {exc}")
            return
        ctype = asset.header("content-type").lower()
        if asset.status != 200 or not asset.body:
            report.fail(f"GET {bundle_src}", f"expected non-empty 200 JS, got {asset.status}")
        elif "javascript" not in ctype:
            report.fail(f"GET {bundle_src}", f"expected javascript content-type, got {ctype!r}")
        else:
            report.ok(f"GET {bundle_src}", f"200 {len(asset.body)} bytes")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="ProofMesh anonymous staging smoke check")
    parser.add_argument("--base", required=True, help="Staging base URL (e.g. https://proofmesh.dwknowledge.cloud)")
    parser.add_argument("--expect-commit", default=None, help="Expected Host commit SHA (full or prefix)")
    parser.add_argument("--expect-web-commit", default=None, help="Expected Web /release.txt SHA")
    parser.add_argument("--skip-web", action="store_true", help="Skip frontend SPA /release.txt and HTML/JS checks")
    parser.add_argument("--min-public-projects", type=int, default=0, help="Minimum public projects required (>0 fails)")
    parser.add_argument("--min-online-verifiers", type=int, default=0, help="Minimum online verifiers required (>0 fails)")
    parser.add_argument("--timeout", type=float, default=15.0, help="Per-request timeout in seconds")
    args = parser.parse_args(argv)

    report = run_smoke(
        args.base,
        expect_commit=args.expect_commit or None,
        expect_web_commit=args.expect_web_commit or None,
        skip_web=args.skip_web,
        min_public_projects=args.min_public_projects,
        min_online_verifiers=args.min_online_verifiers,
        timeout=args.timeout,
    )
    return 0 if not report.failures else 1


if __name__ == "__main__":
    raise SystemExit(main())
