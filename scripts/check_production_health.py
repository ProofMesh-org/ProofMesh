"""Compare the public site with the published GitHub release, independently of main."""
import gzip
import hashlib
import io
import zlib
import http.client
import json
import os
import re
import subprocess
import sys
import time
from html.parser import HTMLParser

REPO = "ProofMesh-org/ProofMesh"
MISSING = "/assets/proofmesh-health-probe-00000000.js"
RETIRED_HEARTBEAT = "/api/verifiers/heartbeat"
LIMIT = 16 * 1024 * 1024
MAX_ENTRY_ASSETS = 32
SHA = re.compile(r"[0-9a-f]{40}")
ASSET = re.compile(r"(?:\./|/)?assets/[A-Za-z0-9_][\w.-]*-[A-Za-z0-9_-]{8}\.(js|css)", re.ASCII)


class HealthError(RuntimeError):
    """Only constant diagnostics and validated identifiers may appear in logs."""


def require(condition, message):
    if not condition:
        raise HealthError(message)


def retry(label, operation):
    for attempt in range(3):
        try:
            return operation()
        except (OSError, http.client.HTTPException, subprocess.SubprocessError):
            if attempt == 2:
                raise HealthError(f"{label} unavailable after 3 attempts") from None
            time.sleep(1 + attempt)


def gh(*args):
    return retry("GitHub", lambda: subprocess.run(
        ["gh", *args], check=True, timeout=25, capture_output=True, stdin=subprocess.DEVNULL,
    ).stdout)


def parse_json(data, label):
    try:
        obj = json.loads(data)
    except (ValueError, RecursionError):
        raise HealthError(f"invalid JSON at {label}") from None
    require(isinstance(obj, dict), f"expected object at {label}")
    return obj


def api(path):
    return parse_json(gh("api", "--hostname", "github.com", f"repos/{path}",
                         "-H", "Accept: application/vnd.github.raw+json"), "GitHub")


def latest():
    tag = api(f"{REPO}/releases/latest").get("tag_name")
    require(isinstance(tag, str) and re.fullmatch(r"v\d{1,6}\.\d{1,6}\.\d{1,6}", tag, re.ASCII),
            "invalid Latest tag")
    receipt = parse_json(gh("release", "download", tag, "--repo", f"github.com/{REPO}",
                            "--pattern", "release.json", "--output", "-"), "release.json")
    # The commits API resolves annotated tags too. target_commitish can be a branch name.
    commit = api(f"{REPO}/commits/refs/tags/{tag}").get("sha")
    require(isinstance(commit, str) and SHA.fullmatch(commit) and receipt.get("engine") == commit
            and receipt.get("version") == tag[1:], "Latest tag and release.json disagree")
    return receipt


def production_origin():
    origin = os.environ.get("PROOFMESH_PRODUCTION_ORIGIN", "")
    label = r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
    match = re.fullmatch(rf"https://{label}(?:\.{label})+(?::([0-9]{{1,5}}))?", origin)
    require(match is not None and (not match[1] or 1 <= int(match[1]) <= 65535),
            "PROOFMESH_PRODUCTION_ORIGIN must be a bare HTTPS origin")
    return origin


def fetch(path):
    # No redirects, cookies, proxy credentials or GitHub token on public requests.
    def request():
        connection = http.client.HTTPSConnection(production_origin().removeprefix("https://"), timeout=20)
        try:
            connection.request("GET", path, headers={"Accept-Encoding": "gzip"})
            response = connection.getresponse()
            if response.status in (408, 429) or response.status >= 500:
                raise OSError("transient HTTP failure")
            data = response.read(LIMIT + 1)
            require(len(data) <= LIMIT, f"response too large at {path}")
            encoding = response.headers.get("Content-Encoding", "identity").lower()
            require(encoding in ("identity", "gzip"), f"unexpected encoding at {path}")
            if encoding == "gzip":
                try:
                    with gzip.GzipFile(fileobj=io.BytesIO(data)) as stream:
                        data = stream.read(LIMIT + 1)
                except (OSError, EOFError, zlib.error):
                    raise HealthError(f"invalid compressed data at {path}") from None
                require(len(data) <= LIMIT, f"decoded response too large at {path}")
            return response.status, response.headers.get_content_type(), data
        finally:
            connection.close()

    return retry(path, request)


def post_json(path, payload=b"{}"):
    # No redirects, cookies, proxy credentials or GitHub token on public requests.
    def request():
        connection = http.client.HTTPSConnection(production_origin().removeprefix("https://"), timeout=20)
        try:
            connection.request(
                "POST",
                path,
                body=payload,
                headers={
                    "Accept-Encoding": "gzip",
                    "Content-Type": "application/json",
                },
            )
            response = connection.getresponse()
            if response.status in (408, 429) or response.status >= 500:
                raise OSError("transient HTTP failure")
            data = response.read(LIMIT + 1)
            require(len(data) <= LIMIT, f"response too large at {path}")
            encoding = response.headers.get("Content-Encoding", "identity").lower()
            require(encoding in ("identity", "gzip"), f"unexpected encoding at {path}")
            if encoding == "gzip":
                try:
                    with gzip.GzipFile(fileobj=io.BytesIO(data)) as stream:
                        data = stream.read(LIMIT + 1)
                except (OSError, EOFError, zlib.error):
                    raise HealthError(f"invalid compressed data at {path}") from None
                require(len(data) <= LIMIT, f"decoded response too large at {path}")
            request_id = response.headers.get("X-Request-Id", "")
            return response.status, response.headers.get_content_type(), request_id, data
        finally:
            connection.close()

    return retry(path, request)


def get(path, *allowed):
    status, mime, data = fetch(path)
    require(status == 200 and data.strip(), f"empty response or HTTP {status} at {path}")
    require(not allowed or mime in allowed, f"wrong MIME type at {path}")
    return data


def client_file(bundle, version):
    files = bundle.get("files")
    entry = files.get("client.pyz") if isinstance(files, dict) else None
    require(isinstance(version, str) and bool(version) and bundle.get("client_version") == version
            and "channel" not in bundle and isinstance(entry, dict), "wrong stable Client bundle")
    return entry


def check_client(receipt):
    channel = receipt.get("channel")
    require(isinstance(channel, str) and SHA.fullmatch(channel), "invalid Client channel commit")
    # Hosted installers may differ from v3-dist. The executable must be identical.
    pinned = api(f"ProofMesh-org/proofmesh-client/contents/client-bundle.json?ref={channel}")
    hosted = parse_json(get("/client/v3/client-bundle.json"), "hosted Client")
    version = receipt.get("client_version")
    expected = client_file(pinned, version)
    actual = client_file(hosted, version)
    body = get("/client/v3/client.pyz")
    digest = hashlib.sha256(body).hexdigest()
    require(expected.get("sha256") == actual.get("sha256") == digest
            and expected.get("size") == actual.get("size") == len(body)
            and get("/client/v3/client.pyz.sha256").strip() == digest.encode(),
            "Client pyz digest or size mismatch")


class EntryAssets(HTMLParser):
    def __init__(self):
        super().__init__()
        self.scripts = set()
        self.links = set()

    def handle_starttag(self, tag, attrs):
        if tag not in ("script", "link"):
            return
        value = dict(attrs).get("src" if tag == "script" else "href")
        match = ASSET.fullmatch(value or "")
        if not match or (tag == "script" and match[1] != "js"):
            return
        path = "/" + value.lstrip("./")
        # Prioritize executable entries regardless of link order. Reused URLs need one GET.
        (self.scripts if tag == "script" else self.links).add(path)
        require(len(self.scripts | self.links) <= MAX_ENTRY_ASSETS, "too many hashed homepage assets")


def is_html(mime, body):
    return mime in ("text/html", "application/xhtml+xml") or body.removeprefix(b"\xef\xbb\xbf").lstrip().startswith(b"<")


def check_web(receipt):
    parser = EntryAssets()
    parser.feed(get("/", "text/html").decode("utf-8", "replace"))
    parser.close()
    require(parser.scripts, "no hashed JS entry script in homepage")
    for path in sorted(parser.scripts) + sorted(parser.links - parser.scripts):
        allowed = ("text/css",) if path.endswith(".css") else ("application/javascript", "text/javascript")
        body = get(path, *allowed)
        require(not is_html("", body), f"HTML instead of asset at {path}")

    status, mime, data = fetch(MISSING)
    if status == 404 and not is_html(mime, data):
        return
    legacy = tuple(map(int, receipt["version"].split("."))) < (4, 4, 0) and "web_sha256" not in receipt
    if legacy and status in (200, 404) and is_html(mime, data):
        print("::warning::Legacy Web serves HTML for missing JS. Check Caddy assets routing.")
        return
    raise HealthError("missing hashed JS must return HTTP 404 without HTML")


def check_retired_routes():
    # Ensure retired verifier heartbeat reaches pm-host (404 route_retired with
    # pm-host X-Request-Id) rather than being intercepted by stale Caddy rules
    # (e.g. empty 401 without X-Request-Id, which causes legacy workers to retry
    # in a tight loop).
    status, _mime, request_id, data = post_json(RETIRED_HEARTBEAT, b"{}")
    require(
        status == 404,
        f"retired {RETIRED_HEARTBEAT} returned HTTP {status} instead of 404 (check Caddy routing drift)",
    )
    require(
        isinstance(request_id, str) and request_id.startswith("pm-"),
        f"retired {RETIRED_HEARTBEAT} missing pm-host X-Request-Id header (check Caddy routing drift)",
    )
    payload = parse_json(data, RETIRED_HEARTBEAT)
    require(
        payload.get("error") == "route_retired",
        f"retired {RETIRED_HEARTBEAT} must return error=route_retired",
    )


def check():
    origin = production_origin()
    receipt = latest()
    runtime = parse_json(get("/api/runtime"), "runtime")
    require(runtime.get("version") == receipt["version"] and runtime.get("commit") == receipt["engine"],
            "public runtime differs from Latest version or commit")
    if "production_origin" in receipt:
        require(receipt["production_origin"] == origin, "Latest production origin differs from configured origin")
        bootstrap = parse_json(get("/api/web/bootstrap"), "bootstrap")
        require(bootstrap.get("commit") == receipt["engine"]
                and bootstrap.get("installer_origin") == origin
                and bootstrap.get("installer_channel") == "stable",
                "public bootstrap differs from Latest origin or stable installer channel")
    print(f"OK Latest v{receipt['version']} at {receipt['engine'][:12]} matches runtime")
    online = parse_json(get("/api/cluster/live?public=1"), "public cluster").get("online")
    total = online.get("total_nodes") if isinstance(online, dict) else None
    require(type(total) is int and total >= 0 and isinstance(online.get("verifiers"), dict),
            "invalid public cluster snapshot")
    check_retired_routes()
    check_client(receipt)
    check_web(receipt)
    print("OK public cluster, retired routes, Client bundle and Web assets")


def main():
    try:
        check()
    except HealthError as exc:
        print(f"FAIL {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
