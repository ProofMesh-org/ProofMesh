#!/usr/bin/env python3
"""Forced SSH command. Install outside the checkout, owned by root (see README)."""
from contextlib import ExitStack, contextmanager
import errno
import fcntl
import gzip
import hashlib
import http.client
from html.parser import HTMLParser
import json
import mimetypes
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen

BASE = Path("/opt/proofmesh/production")
PUBLIC = None  # Selected from the trusted release receipt before any deployment probe.
SMOKE_TOKEN = Path("/etc/proofmesh-smoke/prover.token")
TRUSTED_OAUTH_ENV = Path("/etc/proofmesh/server.env")
SHA = re.compile("[a-f0-9]{40}")
DIGEST = re.compile("[a-f0-9]{64}")
MAX_RELEASE_BYTES = 512 * 1024**2
RESERVE_BYTES = 4 * 1024**3
MCP_TIMEOUT_SECONDS = 30
MCP_BUDGET_SECONDS = 60
MCP_RETRY_DELAY_SECONDS = 2
CLIENT_FILES = ("client-bundle.json", "client.pyz", "client.pyz.sha256", "install.sh", "install.ps1")
HOSTED_CHECKSUMS = ("client-bundle.json.sha256", "install.sh.sha256", "install.ps1.sha256")
HOSTED_CLIENT_FILES = CLIENT_FILES + HOSTED_CHECKSUMS
WEB_ASSET = re.compile(r"assets/(?:[\w-][\w.-]*/)*[\w-][\w.-]*", re.ASCII)
WEB_MANIFEST = "web-manifest.json"
WEB_CHECKSUMS = "web-sha256.txt"
HOST_SLOTS = {"blue": "127.0.0.1:8788", "green": "127.0.0.1:8789"}
HOST_SLOT_FILE = "host-slot"
HOST_UPSTREAM_FILE = "host-upstream.caddy"
HOST_MARKERS_FILE = "host-markers.caddy"
HOST_ROUTE_HEADER = "X-ProofMesh-Route"
# Cover one default Caddy HTTP dial timeout for requests that selected the
# previous slot but have not connected to its Host yet.
HOST_ROUTE_DRAIN_SECONDS = 3
HOST_LOCAL_PORT = 8790
HOST_LOCAL_FILE = "host-loopback.caddy"
HOST_CONSUMERS = (
    ("pm-verifier-server.service", "PM_VERIFY_HOST_URL"),
    ("proofmesh-goldbach-adapter.service", "PROOFMESH_BASE_URL"),
)
PROXY_SERVICE = "caddy.service"
HOST_PROXY_FILE = "host-proxy-service"
PROXY_UNITS = (PROXY_SERVICE, "proofmesh-proxy.service")
ROLLBACK_PENDING = "host-rollback-pending"
ROLLBACK_HEADER = "X-ProofMesh-Rollback"


def validated_production_origin(info):
    origin = info.get("production_origin")
    label = r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
    match = re.fullmatch(rf"https://{label}(?:\.{label})+(?::([0-9]{{1,5}}))?", origin if isinstance(origin, str) else "")
    if match is None or (match[1] and not 1 <= int(match[1]) <= 65535):
        raise ValueError("release receipt requires a bare production HTTPS origin")
    return origin


def parse_trusted_oauth_origin(lines):
    # Read only the exact non-secret field, never source the environment file.
    values = []
    for line in lines:
        match = re.match(r"^\s*PROOFMESH_ORIGIN\s*=", line)
        if match:
            value = line[match.end():].strip()
            if len(value) >= 2 and value[0] == value[-1] and value[0] in ("'", '"'):
                value = value[1:-1]
            values.append(value)
    if len(values) != 1:
        raise ValueError("expected one trusted PROOFMESH_ORIGIN assignment")
    try:
        return validated_production_origin({"production_origin": values[0]})
    except ValueError:
        raise ValueError("invalid trusted PROOFMESH_ORIGIN") from None


def _read_oauth_origin(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "r", encoding="utf-8") as handle:
        meta = os.fstat(handle.fileno())
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != 0 or meta.st_mode & 0o022:
            raise ValueError("trusted OAuth environment file must be root-owned and not writable by others")
        return parse_trusted_oauth_origin(handle)


def trusted_oauth_origin():
    # Single-unit hosts may load OAuth settings from github-login.env. Slot
    # units require server.env. If both files exist they must agree.
    login = TRUSTED_OAUTH_ENV.with_name("github-login.env")
    try:
        origin = _read_oauth_origin(TRUSTED_OAUTH_ENV)
    except FileNotFoundError:
        if _active_host_slot() is not None:
            raise
        return _read_oauth_origin(login)
    try:
        login_origin = _read_oauth_origin(login)
    except FileNotFoundError:
        return origin
    if login_origin != origin:
        raise ValueError("conflicting trusted OAuth origins")
    return origin


def require_trusted_origin(origin):
    if origin != trusted_oauth_origin():
        raise ValueError("production origin differs from trusted OAuth origin")


def require_space(directory, additional=0):
    available = shutil.disk_usage(directory).free
    if available < RESERVE_BYTES + additional:
        raise RuntimeError(
            f"insufficient space on {directory}: {available} bytes available, "
            f"need {additional} bytes plus {RESERVE_BYTES} reserved"
        )


def read(path):
    return json.loads(path.read_text())


def unpack(stream, dest):
    """Accept regular files only. Never extract links, metadata or absolute paths."""
    dest_resolved = Path(dest).resolve(strict=True)
    require_space(dest_resolved, MAX_RELEASE_BYTES)
    remaining = MAX_RELEASE_BYTES
    with tarfile.open(fileobj=stream, mode="r|gz") as archive:
        for count, item in enumerate(archive, 1):
            if count > 10000:
                raise ValueError("too many release entries")
            name = Path(item.name)
            if name.is_absolute() or ".." in name.parts:
                raise ValueError("unsafe archive path")
            if item.isdir():
                continue
            if not item.isfile() or item.issym() or item.islnk() or item.size < 0:
                raise ValueError("invalid release entry or size")
            remaining -= item.size
            if remaining < 0:
                raise ValueError("invalid release entry or size")
            if name.parts[0] not in {"web", "client", "worker"} and str(name) not in {
                "bin/pm-host", "bin/pm-host.sha256", "release.json", "manifest.json",
                WEB_MANIFEST, WEB_CHECKSUMS,
            }:
                raise ValueError("unexpected release entry")
            require_space(dest_resolved, item.size)
            path = dest_resolved / name
            path.parent.mkdir(parents=True, exist_ok=True)
            src = archive.extractfile(item)
            if src is None:
                raise ValueError("invalid release entry or size")
            copied = 0
            with path.open("xb") as out:
                while chunk := src.read(1024 * 1024):
                    copied += len(chunk)
                    if copied > item.size:
                        raise ValueError("release entry size mismatch")
                    out.write(chunk)
    if any(p.is_symlink() for p in dest_resolved.rglob("*")):
        raise ValueError("symbolic links are not allowed in release")
    (dest_resolved / "bin/pm-host").chmod(0o755)
    native_worker = dest_resolved / "worker/pm-worker"
    if native_worker.is_file():
        native_worker.chmod(0o755)


def _verify_sha256(asset, digest_file):
    if not asset.is_file() or not asset.stat().st_size:
        raise ValueError(f"empty asset: {asset.name}")
    if not digest_file.is_file() or not digest_file.stat().st_size:
        raise ValueError(f"missing digest: {digest_file.name}")
    tokens = digest_file.read_text(encoding="utf-8").strip().split()
    expected = tokens[0].lower() if tokens else ""
    if not DIGEST.fullmatch(expected):
        raise ValueError(f"invalid digest: {digest_file.name}")
    h = hashlib.sha256()
    with asset.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            h.update(chunk)
    if h.hexdigest() != expected:
        raise ValueError(f"digest mismatch: {asset.name}")


class WebEntry(HTMLParser):
    """Check the browser's entry points against Vite's output, ignoring runtime /bootstrap.js."""

    def __init__(self):
        super().__init__()
        self.modules = set()
        self.styles = set()
        self.preloads = set()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "script" and attrs.get("type") == "module":
            self.modules.add(attrs.get("src"))
        elif tag == "link" and attrs.get("rel") == "stylesheet":
            self.styles.add(attrs.get("href"))
        elif tag == "link" and attrs.get("rel") == "modulepreload":
            self.preloads.add(attrs.get("href"))


def check_web_manifest(web, manifest, digests):
    if not isinstance(manifest, dict) or not all(isinstance(c, dict) for c in manifest.values()):
        raise ValueError("invalid Web manifest")
    entry = manifest.get("index.html", {})
    if (entry.get("isEntry") is not True or not entry.get("css")
            or not entry.get("dynamicImports")):
        raise ValueError("missing Web entry, stylesheet or lazy import")
    for chunk in manifest.values():
        for key in ("imports", "dynamicImports", "css", "assets"):
            refs = chunk.get(key, [])
            if not isinstance(refs, list) or not all(isinstance(ref, str) for ref in refs):
                raise ValueError(f"invalid Web manifest {key}")
        for key in (*chunk.get("imports", []), *chunk.get("dynamicImports", [])):
            dependency = manifest.get(key, {}).get("file")
            if not isinstance(dependency, str) or not dependency.endswith((".js", ".mjs")):
                raise ValueError(f"missing Web module: {key}")
        for name in (chunk.get("file"), *chunk.get("css", []), *chunk.get("assets", [])):
            if not isinstance(name, str) or not WEB_ASSET.fullmatch(name) or name not in digests:
                raise ValueError(f"missing Web digest: {name}")

    html = WebEntry()
    html.feed((web / "index.html").read_text(encoding="utf-8"))
    html.close()
    scripts = {"/" + name for name in digests if name.endswith((".js", ".mjs"))}
    styles = {"/" + name for name in digests if name.endswith(".css")}
    if ("/" + entry["file"] not in html.modules or not (html.modules | html.preloads) <= scripts
            or not {"/" + name for name in entry["css"]} <= html.styles <= styles):
        raise ValueError("Web entry does not match index.html")


def check_web_build(target, *, allow_legacy=False):
    """New uploads require a build receipt. Older installed trees remain restorable."""
    info = read(target / "release.json")
    checksums = target / WEB_CHECKSUMS
    manifest = target / WEB_MANIFEST
    if (allow_legacy and "web_sha256" not in info
            and not checksums.exists() and not manifest.exists()):
        return {}
    raw = checksums.read_bytes() if checksums.is_file() else b""
    if not raw or hashlib.sha256(raw).hexdigest() != info.get("web_sha256"):
        raise ValueError("missing or invalid Web build checksums")
    digests = {}
    for line in raw.decode("utf-8").splitlines():
        digest, _, name = line.partition("  ")
        if (not DIGEST.fullmatch(digest) or name in digests
                or (name not in ("index.html", WEB_MANIFEST) and not WEB_ASSET.fullmatch(name))):
            raise ValueError("invalid Web checksum entry")
        asset = manifest if name == WEB_MANIFEST else target / "web" / name
        if not asset.is_file() or not asset.stat().st_size:
            raise ValueError(f"missing or empty Web asset: {name}")
        with asset.open("rb") as handle:
            if hashlib.file_digest(handle, "sha256").hexdigest() != digest:
                raise ValueError(f"Web digest mismatch: {name}")
        digests[name] = digest
    if "index.html" not in digests or WEB_MANIFEST not in digests:
        raise ValueError("incomplete Web build checksums")
    del digests[WEB_MANIFEST]
    check_web_manifest(target / "web", read(manifest), digests)
    return digests


def check_release(path, sha):
    info = read(path / "release.json")
    validated_production_origin(info)
    worker = read(path / "worker/worker-bundle.json")
    if info["engine"] != sha or worker["engine_commit"] != sha or worker["engine_version"] != info["version"]:
        raise ValueError("Host and Worker identity mismatch")
    client = read(path / "client/client-bundle.json")
    if client["client_version"] != info["client_version"] or "channel" in client:
        raise ValueError("unexpected client bundle")
    check_web_build(path)
    for file in ("client/install.sh", "client/install.ps1", "client/client.pyz",
                 "client/client.pyz.sha256", "bin/pm-host"):
        if not (path / file).stat().st_size:
            raise ValueError(f"empty asset: {file}")
    if (path / "worker/worker.pyz").exists() or (path / "worker/worker.pyz").is_symlink():
        raise ValueError("retired legacy worker artifact not allowed: worker/worker.pyz")
    _verify_sha256(path / "worker/pm-worker", path / "worker/pm-worker.sha256")
    hosted = path / "web/client/v3"
    if hosted.is_dir():
        hosted_bundle = read(hosted / "client-bundle.json")
        if hosted_bundle["client_version"] != info["client_version"] or "channel" in hosted_bundle:
            raise ValueError("unexpected hosted client bundle")
        for name in HOSTED_CLIENT_FILES:
            if not (hosted / name).is_file() or not (hosted / name).stat().st_size:
                raise ValueError(f"empty asset: web/client/v3/{name}")
        if (hosted / "client.pyz").read_bytes() != (path / "client/client.pyz").read_bytes():
            raise ValueError("hosted and channel client.pyz mismatch")
        for checksum_name in HOSTED_CHECKSUMS:
            asset_name = checksum_name.removesuffix(".sha256")
            raw = (hosted / checksum_name).read_text(encoding="utf-8")
            if not re.fullmatch(r"[a-f0-9]{64}\n", raw):
                raise ValueError(f"invalid hosted checksum format: web/client/v3/{checksum_name}")
            _verify_sha256(hosted / asset_name, hosted / checksum_name)


def preflight(path):
    # Root-owned local PG service definition, never receive a DSN over SSH.
    database = "service=proofmesh-production"
    sql = "SELECT version, name, checksum FROM schema_migrations ORDER BY version"
    rows = subprocess.check_output(
        ["psql", "-XAt", "-v", "ON_ERROR_STOP=1", "-d", database, "-c", sql], text=True
    ).splitlines()
    manifest = read(path / "manifest.json")
    expected = ["|".join((str(m["version"]), m["name"], m["checksum"]))
                for m in [manifest["baseline"], *manifest["migrations"]]]
    if rows != expected:
        raise RuntimeError("schema mismatch: require an approved migration before cutover")
    backups = BASE / "backups"
    backups.mkdir(mode=0o700, exist_ok=True)
    size = subprocess.check_output(
        ["psql", "-XAt", "-v", "ON_ERROR_STOP=1", "-d", database,
         "-c", "SELECT pg_database_size(current_database())"], text=True
    )
    require_space(backups, int(size))
    snapshot = backups / f"{time.time_ns()}-{path.name}.dump"
    # pg_database_size is a planning estimate. Bound actual writes too, including
    # when PostgreSQL or another service consumes space during the dump.
    with tempfile.TemporaryDirectory(dir=backups) as tmp:
        pending = Path(tmp) / "pending.dump"
        with pending.open("xb") as output, subprocess.Popen(
            ["pg_dump", "-Fc", database], stdout=subprocess.PIPE
        ) as dump:
            try:
                os.fchmod(output.fileno(), 0o600)
                while chunk := dump.stdout.read(4 * 1024**2):
                    require_space(backups, len(chunk))
                    output.write(chunk)
            except BaseException:
                dump.kill()
                raise
            if dump.wait():
                raise subprocess.CalledProcessError(dump.returncode, dump.args)
            output.flush()
            os.fsync(output.fileno())
        subprocess.run(["pg_restore", "--list", pending], stdout=subprocess.DEVNULL, check=True)
        require_space(backups)
        pending.rename(snapshot)


def switch(link, target):
    pending = link.with_suffix(".next")
    if pending.is_symlink():
        pending.unlink()
    pending.symlink_to(target)
    try:
        os.replace(pending, link)
        _fsync_dir(link.parent)
    except BaseException:
        pending.unlink(missing_ok=True)
        raise


def _fsync_dir(path):
    flags = os.O_RDONLY
    if hasattr(os, "O_DIRECTORY"):
        flags |= os.O_DIRECTORY
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        if exc.errno in (errno.EBADF, errno.EINVAL):
            return
        raise
    try:
        try:
            os.fsync(fd)
        except OSError as exc:
            if exc.errno in (errno.EBADF, errno.EINVAL):
                return
            raise
    finally:
        os.close(fd)


def fetch(url, *, timeout=5, rollback_id=None):
    req = Request(url, headers={"Accept-Encoding": "gzip"})
    if rollback_id is not None:
        req.add_header("Cache-Control", "no-cache")
    with urlopen(req, timeout=timeout) as response:
        if response.url != url:
            raise ValueError("unexpected redirect")
        if rollback_id is not None and response.headers.get_all(ROLLBACK_HEADER) != [rollback_id]:
            raise _RuntimeMismatch("proxy has not confirmed this rollback")
        body = response.read()
        if response.headers.get("Content-Encoding", "").lower() == "gzip":
            body = gzip.decompress(body)
        return body


def check_github(origin):
    # /api/web/bootstrap advertises GitHub login status and browser bootstrap facts.
    bootstrap = json.loads(fetch(origin + "/api/web/bootstrap"))
    session = json.loads(fetch(origin + "/auth/github/session"))
    if (not isinstance(bootstrap, dict) or bootstrap.get("github_enabled") is not True
            or session != {"login": None, "bound": False}):
        raise RuntimeError("unexpected GitHub bootstrap or anonymous session")

    # Inspect the redirect without following it or logging the temporary state.
    host = urlsplit(origin)
    connection = http.client.HTTPSConnection if host.scheme == "https" else http.client.HTTPConnection
    client = connection(host.netloc, timeout=5)
    try:
        client.request("GET", "/auth/github/callback", headers={"Accept-Encoding": "gzip"})
        with client.getresponse() as response:
            response.read()
            if response.status != 403:
                raise RuntimeError("GitHub callback did not reject missing state")
        client.request("GET", "/auth/github/start", headers={"Accept-Encoding": "gzip"})
        with client.getresponse() as response:
            location = urlsplit(response.getheader("Location", ""))
            params = parse_qs(location.query)
            cookie = response.getheader("Set-Cookie", "").split(";", 1)[0]
            if (response.status != 302 or location.scheme != "https" or location.netloc != "github.com"
                    or location.path != "/login/oauth/authorize"
                    or params.get("redirect_uri") != [PUBLIC + "/auth/github/callback"]
                    or not params.get("client_id") or not params.get("state")
                    or cookie != "__Host-proofmesh_state=" + params["state"][0]
                    or params.get("code_challenge_method") != ["S256"] or not params.get("code_challenge")):
                raise RuntimeError("invalid GitHub authorization redirect")
    finally:
        client.close()


def check_client_files(prefix, directory, files=CLIENT_FILES):
    for name in files:
        route = prefix + "/" + name
        expected = (directory / name).read_bytes()
        if fetch(PUBLIC + route) != expected:
            raise RuntimeError(f"production content mismatch at {route}")


def verify_web(target):
    digests = check_web_build(target, allow_legacy=True)
    if not digests:
        if fetch(PUBLIC + "/") != (target / "web/index.html").read_bytes():
            raise RuntimeError("production content mismatch at /")
        return

    # Reuse one connection across chunks. Never follow redirects or accept SPA fallback HTML.
    host = urlsplit(PUBLIC)
    connection = http.client.HTTPSConnection if host.scheme == "https" else http.client.HTTPConnection
    client = connection(host.netloc, timeout=5)
    try:
        for name in sorted(digests, key=lambda name: name != "index.html"):
            route = "/" if name == "index.html" else "/" + name
            if name.endswith((".js", ".mjs")):
                allowed = ("text/javascript", "application/javascript")
            else:
                allowed = (mimetypes.guess_type(name)[0] or "application/octet-stream",)
            client.request("GET", route, headers={"Accept-Encoding": "gzip"})
            with client.getresponse() as response:
                media = response.getheader("Content-Type", "").partition(";")[0].strip().lower()
                if response.status != 200 or media not in allowed:
                    raise RuntimeError(f"unexpected Web response at {route}: {response.status} {media!r}")
                body = response.read()
                if response.getheader("Content-Encoding", "").lower() == "gzip":
                    body = gzip.decompress(body)
                if hashlib.sha256(body).hexdigest() != digests[name]:
                    raise RuntimeError(f"production content mismatch at {route}")
    finally:
        client.close()


def check_root_installer_redirects(origin):
    # Pure-Rust Host redirects root installer entrypoints to the hosted /client/v3/ channel.
    host = urlsplit(origin)
    connection = http.client.HTTPSConnection if host.scheme == "https" else http.client.HTTPConnection
    client = connection(host.netloc, timeout=5)
    try:
        for name in ("install.sh", "install.ps1"):
            route = "/" + name
            expected = "/client/v3/" + name
            client.request("GET", route, headers={"Accept-Encoding": "gzip"})
            with client.getresponse() as response:
                response.read()
                location = response.getheader("Location", "")
                if response.status not in (301, 302, 307, 308) or location not in (expected, PUBLIC + expected):
                    raise RuntimeError(
                        f"unexpected installer redirect at {route}: {response.status} {location!r}"
                    )
    finally:
        client.close()


def check_smoke_identity():
    # A missing file or a non-traversable parent must stop the release before restart.
    if not SMOKE_TOKEN.is_file() or not SMOKE_TOKEN.stat().st_size or SMOKE_TOKEN.stat().st_mode & 0o077:
        raise RuntimeError("missing or insecure production smoke token")
    subprocess.run(["runuser", "-u", "proofmesh-smoke", "--", "/usr/bin/test", "-r", SMOKE_TOKEN],
                   cwd="/", check=True)


def check_mcp(target):
    require_trusted_origin(PUBLIC)
    # Retry only this read-only subprocess. Let a second timeout escape the
    # general activation retry loop so it cannot incur ten full timeouts.
    deadline = time.monotonic() + MCP_BUDGET_SECONDS
    timeout = MCP_TIMEOUT_SECONDS
    for attempt in (1, 2):
        try:
            _check_mcp_once(target, timeout=timeout)
            break
        except subprocess.TimeoutExpired:
            remaining = deadline - time.monotonic()
            print(f"public MCP handshake {attempt} timed out, {max(0, remaining):.1f}s remaining",
                  file=sys.stderr)
            if attempt == 2 or remaining <= MCP_RETRY_DELAY_SECONDS:
                raise
            time.sleep(MCP_RETRY_DELAY_SECONDS)
            timeout = min(MCP_TIMEOUT_SECONDS, deadline - time.monotonic())
            if timeout <= 0:
                raise


def _check_mcp_once(target, *, timeout):
    messages = [
        {"jsonrpc": "2.0", "id": i, "method": method, "params": {}}
        for i, method in enumerate(("initialize", "tools/list"), 1)
    ]
    proxy = subprocess.run(
        ["runuser", "-u", "proofmesh-smoke", "--", "/usr/bin/python3", "-I",
         target / "client/client.pyz", "mcp", "--url", PUBLIC + "/mcp",
         "--token-file", SMOKE_TOKEN],
        cwd="/", env={"PATH": "/usr/bin:/usr/sbin"}, text=True, capture_output=True,
        input="".join(json.dumps(message) + "\n" for message in messages), timeout=timeout, check=True,
    )
    responses = [json.loads(line) for line in proxy.stdout.splitlines()]
    results = {r["id"]: r["result"] for r in responses if "result" in r}
    tools = {tool["name"] for tool in results.get(2, {}).get("tools", [])}
    canonical = {"claim_node", "submit_proof", "get_verification_job"}
    legacy = {"claim_next_node", "verify_draft", "get_verification_job"}
    if 1 not in results or not (canonical <= tools or legacy <= tools):
        raise RuntimeError("public MCP did not expose the participant contract")


def check_cluster(origin):
    url = origin + "/api/cluster/live?public=1"
    try:
        body = fetch(url, timeout=30)
    except TimeoutError:
        # A cold snapshot can exceed the short deadline used for static files.
        body = fetch(url, timeout=30)
    json.loads(body)


def _active_host_slot():
    slot_file = BASE / HOST_SLOT_FILE
    if slot_file.is_symlink():
        raise RuntimeError(f"invalid {HOST_SLOT_FILE}: symbolic link not allowed")
    if not slot_file.exists():
        upstream = BASE / HOST_UPSTREAM_FILE
        if (_marker_slot() is not None or
                (os.path.lexists(upstream) and _upstream_directives(upstream) == [f"import {HOST_MARKERS_FILE}"])):
            raise RuntimeError(f"Host route marker without {HOST_SLOT_FILE}")
        return None
    if not slot_file.is_file():
        raise RuntimeError(f"invalid {HOST_SLOT_FILE}: expected regular file")
    slot = slot_file.read_text(encoding="utf-8").strip()
    if slot not in HOST_SLOTS:
        raise RuntimeError(f"invalid {HOST_SLOT_FILE}: {slot!r}")
    return slot


def _host_unit(slot=None):
    return f"pm-host@{slot}.service" if slot else "pm-host.service"


def _host_origin(slot=None):
    return f"http://{HOST_SLOTS[slot]}" if slot else "http://127.0.0.1:8788"


def _upstream_snippet(slot):
    return f"reverse_proxy {HOST_SLOTS[slot]}\n"


def _host_proxy_unit():
    """Only a local, root-owned setting can select the production proxy."""
    path = BASE / HOST_PROXY_FILE

    def open_local(name, flags):
        return os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK)

    try:
        with open(path, "rb", opener=open_local) as handle:
            info = os.fstat(handle.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
                raise RuntimeError(f"unsafe {HOST_PROXY_FILE}: require root-owned regular file without group/other write")
            raw = handle.read(64)
    except FileNotFoundError:
        return PROXY_SERVICE
    except OSError as exc:
        raise RuntimeError(f"cannot safely open {HOST_PROXY_FILE}") from exc
    for unit in PROXY_UNITS:
        if raw in (unit.encode(), (unit + "\n").encode()):
            return unit
    raise RuntimeError(f"invalid {HOST_PROXY_FILE}: expected one of {', '.join(PROXY_UNITS)}")


def _check_host_proxy(*, markers=False):
    unit = _host_proxy_unit()
    expected = {"Id": unit, "LoadState": "loaded", "ActiveState": "active", "CanReload": "yes"}
    try:
        output = subprocess.check_output(
            ["systemctl", "show", unit, "--property=" + ",".join(expected)],
            text=True, timeout=10, stderr=subprocess.PIPE,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(f"cannot check reload support for {unit}") from exc
    actual = dict(line.split("=", 1) for line in output.splitlines() if "=" in line)
    if markers and actual.get("CanReload") == "no":
        # A verified static route changes via rename; Caddy never reloads.
        del expected["CanReload"]
    missing = [f"{key}={value}" for key, value in expected.items() if actual.get(key) != value]
    if missing:
        action = "marker routing" if markers else "reload"
        raise RuntimeError(f"{unit} is not ready for {action}: require {', '.join(missing)}")
    return unit


def _consumer_endpoint(unit, key):
    """Inspect only the known live unit. Never log process environment values."""
    try:
        output = subprocess.check_output(
            ["systemctl", "show", unit, "--property=Id,LoadState,ActiveState,MainPID"],
            text=True, timeout=5, stderr=subprocess.PIPE,
        )
        props = dict(line.split("=", 1) for line in output.splitlines() if "=" in line)
        if props["Id"] != unit:
            raise ValueError
        pid = int(props["MainPID"])
        if props["ActiveState"] == "inactive" and pid == 0:
            return None
        if props["LoadState"] != "loaded" or props["ActiveState"] != "active" or pid <= 1:
            raise ValueError
        prefix = key.encode() + b"="
        entries = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        values = [entry[len(prefix):].decode().strip() for entry in entries if entry.startswith(prefix)]
        if not values and key == "PM_VERIFY_HOST_URL":
            return None  # A static-only Verifier need not use Host authentication.
        if len(values) != 1 or not values[0]:
            raise ValueError
        return values[0]
    except (KeyError, OSError, ValueError, subprocess.SubprocessError):
        raise RuntimeError(f"cannot verify live {key} for {unit}") from None


def _check_host_consumers():
    """Detect internal callers that would be stranded by stopping either slot."""
    required = (BASE / HOST_LOCAL_FILE).exists()
    direct = []
    for unit, key in HOST_CONSUMERS:
        raw = _consumer_endpoint(unit, key)
        if raw is None:
            continue
        try:
            url = urlsplit(raw)
            if not url.hostname or url.scheme not in ("http", "https"):
                raise ValueError
            port = url.port
        except ValueError:
            raise RuntimeError(f"invalid live {key} for {unit}") from None
        if port in {int(addr.rsplit(":", 1)[1]) for addr in HOST_SLOTS.values()}:
            direct.append(f"{unit} ({key})")
        elif port == HOST_LOCAL_PORT:
            if raw.removesuffix("/") != f"http://127.0.0.1:{HOST_LOCAL_PORT}":
                raise RuntimeError(f"unexpected loopback origin for {unit} ({key})")
            required = True
    if direct:
        raise RuntimeError("Host consumers pinned to a slot port: " + ", ".join(direct))
    return required


def _verify_host_loopback(target, *, rollback_id=None, route=None):
    # Never follow redirects, consult HTTP_PROXY, or use a URL supplied by a unit.
    client = http.client.HTTPConnection("127.0.0.1", HOST_LOCAL_PORT, timeout=3)
    _verify_proxy_runtime(target, client, "loopback", rollback_id=rollback_id, route=route)


def _verify_proxy_runtime(target, client, label, *, rollback_id=None, route=None):
    try:
        expected = read(target / "release.json")
        path = "/api/runtime"
        if route is not None:
            path += "?pm_route_probe=" + os.urandom(16).hex()
        client.request("GET", path, headers={"Cache-Control": "no-cache"})
        with client.getresponse() as response:
            if response.status != 200:
                raise RuntimeError(f"{label} proxy returned HTTP {response.status}")
            if rollback_id is not None and response.headers.get_all(ROLLBACK_HEADER) != [rollback_id]:
                raise _RuntimeMismatch(f"{label} proxy has not confirmed this rollback")
            if route is not None and response.headers.get_all(HOST_ROUTE_HEADER) != [route]:
                raise _RuntimeMismatch(f"{label} proxy has not confirmed the selected Host route")
            body = response.read(65537)
            if len(body) > 65536:
                raise RuntimeError(f"{label} runtime response too large")
            info = json.loads(body)
    finally:
        client.close()
    if (not isinstance(info, dict) or info.get("version") != expected["version"]
            or info.get("commit") != expected["engine"]):
        raise _RuntimeMismatch(f"{label} proxy is serving the wrong Host release")


def _require_route_file(path, *, directory=False, empty=False):
    info = path.lstat()
    correct_type = stat.S_ISDIR(info.st_mode) if directory else stat.S_ISREG(info.st_mode)
    if (not correct_type or info.st_uid != 0 or info.st_mode & 0o022
            or (empty and (info.st_size or info.st_nlink != 1))):
        raise RuntimeError(f"unsafe Host route path: {path.name}")


def _marker_slot():
    selected = None
    for slot in HOST_SLOTS:
        try:
            _require_route_file(BASE / f"host-route-{slot}", empty=True)
        except FileNotFoundError:
            continue
        if selected is not None:
            raise RuntimeError("multiple Host route markers")
        selected = slot
    return selected


def _move_host_marker(source, target):
    if _marker_slot() != source:
        raise RuntimeError("Host route marker changed during cutover")
    # One directory, one rename, no point at which both names are absent.
    os.rename(BASE / f"host-route-{source}", BASE / f"host-route-{target}")
    _fsync_dir(BASE)


def _verify_host_route(target, slot, loopback):
    if _marker_slot() != slot:
        raise RuntimeError("Host route marker does not match the selected slot")
    public = urlsplit(PUBLIC)
    connection = http.client.HTTPSConnection if public.scheme == "https" else http.client.HTTPConnection
    _verify_proxy_runtime(target, connection(public.netloc, timeout=5), "public", route=slot)
    if loopback:
        _verify_host_loopback(target, route=slot)


def _confirm_before_marker_drain(target, slot, loopback, switched_at):
    _verify_host_route(target, slot, loopback)
    if switched_at is None:
        return
    # Count time spent on public gates. New traffic already uses the new
    # route. Host graceful shutdown only protects connections it has accepted.
    remaining = switched_at + HOST_ROUTE_DRAIN_SECONDS - time.monotonic()
    if remaining > 0:
        time.sleep(remaining)
        _verify_host_route(target, slot, _check_host_consumers() or loopback)


def _upstream_directives(path):
    if not stat.S_ISREG(path.lstat().st_mode):
        raise RuntimeError(f"expected regular file: {path}")
    return [
        line.strip()
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]


def _check_host_upstream_consistency(active_slot, upstream_file):
    try:
        directives = _upstream_directives(upstream_file)
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(
            f"inconsistent blue/green state: cannot read {upstream_file} while "
            f"{HOST_SLOT_FILE} selects {active_slot}; repair the upstream file before retrying"
        ) from exc
    if directives == [f"import {HOST_MARKERS_FILE}"]:
        _require_route_file(BASE, directory=True)
        _require_route_file(upstream_file)
        _require_route_file(BASE / HOST_MARKERS_FILE)
        if _marker_slot() != active_slot:
            raise RuntimeError(f"Host route marker does not match {HOST_SLOT_FILE}={active_slot}")
        return True
    if directives != [_upstream_snippet(active_slot).strip()] or _marker_slot() is not None:
        raise RuntimeError(
            f"inconsistent blue/green state: {upstream_file.name} does not match "
            f"{HOST_SLOT_FILE}={active_slot}; repair the upstream file before retrying"
        )
    return False


def _write_file_atomic(path, content, *, mode=0o644):
    data = content.encode("utf-8") if isinstance(content, str) else content
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".next")
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
            os.fchmod(handle.fileno(), mode)
        os.replace(tmp, path)
        _fsync_dir(path.parent)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


class _RuntimeMismatch(RuntimeError):
    """A healthy proxy may briefly serve the previous release after reload."""


def _verify_runtime_origin(origin, expected_info, *, rollback_id=None):
    runtime = json.loads(fetch(origin + "/api/runtime", rollback_id=rollback_id))
    if runtime["version"] != expected_info["version"]:
        raise _RuntimeMismatch("wrong runtime version")
    if runtime.get("commit") != expected_info["engine"]:
        raise _RuntimeMismatch("wrong runtime commit")
    if "production_origin" in expected_info:
        expected = validated_production_origin(expected_info)
        if runtime.get("installer_origin") != expected or runtime.get("installer_channel") != "stable":
            raise RuntimeError("wrong production installer origin or channel")
    check_cluster(origin)
    if runtime.get("github_login") is not True:
        raise RuntimeError("GitHub login not advertised")


class _HostProcessMissing(RuntimeError):
    """The service manager positively reported MainPID=0."""


class _HostExecutableMismatch(RuntimeError):
    """Type=simple can report a PID before exec installs the selected binary."""


def verify_host_slot(target, slot=None):
    unit = _host_unit(slot)
    pid = subprocess.check_output(
        ["systemctl", "show", unit, "-p", "MainPID", "--value"], text=True
    ).strip()
    if pid == "0":
        raise _HostProcessMissing(f"{unit} is not running")
    if not pid.isdigit() or int(pid) <= 0:
        raise RuntimeError(f"{unit} is not running")
    if not (target / "bin/pm-host").samefile(f"/proc/{pid}/exe"):
        raise _HostExecutableMismatch(f"{unit} is not running the selected binary")
    _verify_runtime_origin(_host_origin(slot), read(target / "release.json"))


def verify_host_public_runtime(target, *, rollback_id=None):
    info = read(target / "release.json")
    origin = validated_production_origin(info) if "production_origin" in info else PUBLIC
    _verify_runtime_origin(origin, info, rollback_id=rollback_id)


def verify_host_public(target):
    verify_host_public_runtime(target)
    check_root_installer_redirects(PUBLIC)
    check_mcp(target)
    check_github(PUBLIC)


def verify(component, target):
    if component == "host":
        verify_host_slot(target, _active_host_slot())
        verify_host_public(target)
    else:
        verify_web(target)
        hosted = target / "web/client/v3"
        if hosted.is_dir():
            check_client_files("/client/v3", hosted, HOSTED_CLIENT_FILES)
        else:
            check_client_files("/client/v3", target / "client")
        check_root_installer_redirects(PUBLIC)


@contextmanager
def component_lock(component):
    # Share locks with proofmesh-prod-web-deploy (.deploy-web.lock) and
    # proofmesh-prod-host-deploy (.deploy-host.lock) across link read, verify, and rollback.
    name = ".deploy-web.lock" if component == "assets" else ".deploy-host.lock"
    with (BASE / name).open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def _snapshot_link(link):
    if link.is_symlink():
        return link.readlink()
    if link.is_dir():
        raise IsADirectoryError(link)
    if link.exists():
        raise FileExistsError(link)
    return None


def _restore_link(link, saved):
    if saved is None:
        if link.is_symlink():
            link.unlink()
    elif not link.is_symlink() or link.readlink() != saved:
        switch(link, saved)


def _snapshot_file(path):
    if path.is_symlink():
        raise RuntimeError(f"expected regular file, got symlink: {path}")
    if path.is_dir():
        raise IsADirectoryError(path)
    if path.exists():
        return path.read_bytes(), path.stat().st_mode & 0o777
    return None, 0o644


def _restore_file(path, saved, mode):
    if saved is None:
        if path.exists() or path.is_symlink():
            path.unlink()
    else:
        current = path.read_bytes() if path.is_file() and not path.is_symlink() else None
        if current != saved:
            _write_file_atomic(path, saved, mode=mode)


def _preserve_link(rollback, link, *, restart_host=True):
    """Remember the link itself, including relative targets and absent history."""
    saved = _snapshot_link(link)

    def restore():
        changed = (saved is not None) and (not link.is_symlink() or link.readlink() != saved)
        _restore_link(link, saved)
        if changed and restart_host and link == BASE / "host":
            subprocess.run(["systemctl", "restart", "pm-host.service"], check=True)
            subprocess.run(["systemctl", "is-active", "--quiet", "pm-host.service"], check=True)

    rollback.callback(restore)


def _retry_verify(check, *, attempts=10, after_reload=False, starting_slot=False):
    # The first MainPID can precede exec, which in turn precedes bind.
    # Share one short probe budget without spending the normal cold-start retries.
    early = iter((0.1, 0.25, 0.5)) if starting_slot else iter(())
    was_missing = False
    while attempts > 0:
        try:
            check()
            return
        except (OSError, RuntimeError, ValueError, http.client.HTTPException, subprocess.CalledProcessError) as exc:
            missing = starting_slot and isinstance(exc, _HostProcessMissing)
            if missing and was_missing:
                # A second zero after the initial restart interval fences a
                # failed candidate before any route, link or boot-unit commit.
                raise
            was_missing = missing
            if isinstance(exc, (OSError, _HostExecutableMismatch)):
                delay = next(early, None)
                if delay is not None:
                    time.sleep(delay)
                    continue
            # Only a stale Host or proxy identity on the first GET qualifies. The short probe
            # does not consume a normal retry or replay any business request.
            if after_reload and isinstance(exc, _RuntimeMismatch):
                after_reload = False
                time.sleep(0.05)
                continue
            after_reload = False
            attempts -= 1
            if not attempts:
                raise
            time.sleep(1 if missing else 2)


def _boot_enabled(unit):
    result = subprocess.run(
        ["systemctl", "is-enabled", unit], check=False, stdout=subprocess.PIPE, text=True
    )
    state = result.stdout.strip()
    if state == "enabled" and result.returncode == 0:
        return True
    if state == "disabled" and result.returncode == 1:
        return False
    raise RuntimeError(f"unexpected boot state for {unit}: {state!r} (rc={result.returncode})")


def _activate_host_blue_green(target, old, active_slot):
    # Drain in-flight catalog commits before standby reads PG. Both slots
    # reject writes until public verification and any rollback have finished.
    directory = os.open(BASE, os.O_RDONLY | os.O_DIRECTORY)
    try:
        fcntl.flock(directory, fcntl.LOCK_EX)
        return _switch_host_slots(target, old, active_slot)
    finally:
        os.close(directory)


def _switch_host_slots(target, old, active_slot):
    standby_slot = "green" if active_slot == "blue" else "blue"
    link = BASE / "host"
    previous = BASE / "host-previous"
    active_link = BASE / f"host-{active_slot}"
    standby_link = BASE / f"host-{standby_slot}"
    slot_file = BASE / HOST_SLOT_FILE
    upstream_file = BASE / HOST_UPSTREAM_FILE
    active_unit = _host_unit(active_slot)
    standby_unit = _host_unit(standby_slot)

    markers = _check_host_upstream_consistency(active_slot, upstream_file)

    if not active_link.is_symlink() or active_link.resolve() != old:
        raise RuntimeError(f"inconsistent blue/green state: {active_link.name} does not match host")
    loopback_required = _check_host_consumers()
    if markers:
        _verify_host_route(old, active_slot, loopback_required)
    elif loopback_required:
        _verify_host_loopback(old)
    if old == target:
        verify("host", target)
        # A previous run may have died after committing the links but before
        # aligning boot units. Repair only verified traffic, without restarting it.
        # The initial blue configuration ships with full-line comments.
        if upstream_file.is_symlink():
            raise RuntimeError(f"expected regular file, got symlink: {upstream_file}")
        directives = _upstream_directives(upstream_file)
        expected = f"import {HOST_MARKERS_FILE}" if markers else _upstream_snippet(active_slot).strip()
        if directives != [expected] or _marker_slot() != (active_slot if markers else None):
            raise RuntimeError("host upstream does not match the committed slot")
        if markers:
            _verify_host_route(target, active_slot, _check_host_consumers() or loopback_required)
        active_enabled = _boot_enabled(active_unit)
        standby_enabled = _boot_enabled(standby_unit)
        if not active_enabled:
            subprocess.run(["systemctl", "enable", active_unit], check=True)
        if standby_enabled:
            subprocess.run(["systemctl", "disable", standby_unit], check=True)
        return

    # Capture both phases' rollback state before changing any link or starting standby.
    saved_standby_link = _snapshot_link(standby_link)
    saved_upstream, upstream_mode = _snapshot_file(upstream_file)
    saved_slot, slot_mode = _snapshot_file(slot_file)
    saved_host_link = _snapshot_link(link)
    saved_previous_link = _snapshot_link(previous)
    # Resolve exactly once. Rollback must address the same daemon even if
    # an operator edits the local setting during the public verification.
    proxy_unit = _check_host_proxy(markers=markers)

    # Phase 1: Boot and loopback-verify the standby slot without touching live traffic.
    try:
        switch(standby_link, target)
        subprocess.run(["systemctl", "restart", standby_unit], check=True)
        _retry_verify(lambda: verify_host_slot(target, standby_slot), starting_slot=True)
    except BaseException:
        subprocess.run(["systemctl", "stop", standby_unit], check=False)
        _restore_link(standby_link, saved_standby_link)
        raise

    # Phase 2: Enable the standby for reboot safety, switch Caddy upstream gracefully to
    # it, commit the slot state, and verify on PUBLIC. The active unit stays enabled until
    # the public verification has passed.
    caddy_switch_attempted = False
    standby_enable_attempted = False
    standby_enabled = False
    active_disable_attempted = False

    try:
        standby_enable_attempted = True
        subprocess.run(["systemctl", "enable", standby_unit], check=True)
        standby_enabled = True
        if markers:
            caddy_switch_attempted = True
            _move_host_marker(active_slot, standby_slot)
            switched_at = time.monotonic()
        else:
            _write_file_atomic(upstream_file, _upstream_snippet(standby_slot))
            caddy_switch_attempted = True
            subprocess.run(["systemctl", "reload", proxy_unit], check=True)
        _write_file_atomic(slot_file, standby_slot + "\n")
        switch(link, target)
        _retry_verify(lambda: verify_host_public(target), after_reload=True)
        # Pin the initial requirement even if a consumer is restarted mid-cutover.
        loopback_required = _check_host_consumers() or loopback_required
        if markers:
            _confirm_before_marker_drain(target, standby_slot, loopback_required, switched_at)
        elif loopback_required:
            _retry_verify(lambda: _verify_host_loopback(target), attempts=3, after_reload=True)

        # The old unit remains enabled through public verification. Disable it only after
        # the new slot has passed every public gate.
        active_disable_attempted = True
        subprocess.run(["systemctl", "disable", active_unit], check=True)

        switch(previous, old)
    except BaseException as exc:
        # Rollback: verify old slot health first, restore Caddy and confirm public traffic
        # is back on old BEFORE stopping standby or removing host-<standby>. If rollback
        # cannot be confirmed, keep standby alive and linked so live Caddy does not 502.
        traffic_restored = False
        pending = BASE / ROLLBACK_PENDING
        rollback_id = None
        try:
            if caddy_switch_attempted:
                rollback_id = os.urandom(16).hex()
                _write_file_atomic(pending, rollback_id + "\n", mode=0o600)
            subprocess.run(["systemctl", "is-active", "--quiet", active_unit], check=True)
            verify_host_slot(old, active_slot)
            restored_at = None
            if markers and caddy_switch_attempted:
                # The forward rename may have failed before or after committing.
                if _marker_slot() == standby_slot:
                    _move_host_marker(standby_slot, active_slot)
                    restored_at = time.monotonic()
            elif rollback_id is not None:
                # The original upstream can still serve the old commit while an
                # asynchronous forward reload is pending. Only the rollback
                # configuration can return this new response header.
                marker = f"header /api/runtime {ROLLBACK_HEADER} {rollback_id}\n".encode()
                _write_file_atomic(upstream_file, marker + saved_upstream, mode=upstream_mode)
                subprocess.run(["systemctl", "reload", proxy_unit], check=True)
            reload_id = None if markers else rollback_id
            _retry_verify(
                lambda: verify_host_public_runtime(old, rollback_id=reload_id),
                attempts=3, after_reload=reload_id is not None,
            )
            loopback_required = _check_host_consumers() or loopback_required
            if markers:
                _confirm_before_marker_drain(old, active_slot, loopback_required, restored_at)
            elif loopback_required:
                _retry_verify(
                    lambda: _verify_host_loopback(old, rollback_id=rollback_id),
                    attempts=3, after_reload=rollback_id is not None,
                )
            traffic_restored = True
            if not markers:
                _restore_file(upstream_file, saved_upstream, upstream_mode)
            _restore_file(slot_file, saved_slot, slot_mode)
            _restore_link(link, saved_host_link)
            _restore_link(previous, saved_previous_link)
            if standby_enable_attempted or active_disable_attempted:
                subprocess.run(["systemctl", "enable", active_unit], check=True)
        except BaseException as rollback_exc:
            if caddy_switch_attempted and not traffic_restored:
                if not markers:
                    # A reload may still be pending. Never overwrite a static router
                    # or move a marker again when we cannot confirm the live route.
                    try:
                        _write_file_atomic(upstream_file, _upstream_snippet(standby_slot), mode=upstream_mode)
                    except OSError:
                        pass
                if not standby_enabled:
                    subprocess.run(["systemctl", "enable", standby_unit], check=False)
            if not traffic_restored:
                print(
                    f"CRITICAL: blue/green rollback to {active_unit} could not be confirmed "
                    f"({type(rollback_exc).__name__}: {rollback_exc}); keeping {standby_unit} "
                    f"running and {standby_link} intact to avoid 502 (trigger: {type(exc).__name__})",
                    file=sys.stderr,
                )
            else:
                print(
                    f"CRITICAL: public traffic restored to {active_unit}, but rollback cleanup "
                    f"failed ({type(rollback_exc).__name__}: {rollback_exc}); check boot unit "
                    f"enablement and {standby_unit} manually",
                    file=sys.stderr,
                )
            raise exc
        if standby_enable_attempted:
            disable = subprocess.run(["systemctl", "disable", standby_unit], check=False)
            if disable.returncode != 0:
                print(
                    f"CRITICAL: failed to disable rolled-back slot {standby_unit} "
                    f"(rc={disable.returncode}); keeping it running and linked",
                    file=sys.stderr,
                )
                raise exc
        stop = subprocess.run(["systemctl", "stop", standby_unit], check=False)
        if stop.returncode != 0:
            print(
                f"CRITICAL: failed to stop rolled-back slot {standby_unit} "
                f"(rc={stop.returncode}); keeping {standby_link} intact",
                file=sys.stderr,
            )
            raise exc
        _restore_link(standby_link, saved_standby_link)
        if rollback_id is not None:
            pending.unlink()
            _fsync_dir(BASE)
        raise

    # Phase 3: New slot is live, verified, and enabled for reboot. Gracefully drain old slot.
    stop = subprocess.run(["systemctl", "stop", active_unit], check=False)
    if stop.returncode != 0:
        print(
            f"warning: failed to stop drained slot {active_unit} (rc={stop.returncode}); "
            f"{standby_unit} remains active",
            file=sys.stderr,
        )


def activate(component, target, *, expected_current=None):
    with component_lock(component):
        if component == "host" and os.path.lexists(BASE / ROLLBACK_PENDING):
            raise RuntimeError(f"{ROLLBACK_PENDING}: confirm live traffic and reconcile both slots before retrying")
        link = BASE / component
        old = link.resolve(strict=True)
        if component == "host" and expected_current is not None:
            live_current = read(old / "release.json")["engine"]
            if live_current != expected_current:
                raise RuntimeError(
                    f"production host advanced concurrently ({expected_current} -> {live_current})"
                )
        if component == "host":
            active_slot = _active_host_slot()
            if active_slot is not None:
                _activate_host_blue_green(target, old, active_slot)
                return
        web_link = BASE / "web"
        manage_web = component == "assets" and web_link.is_symlink()
        old_web = web_link.resolve(strict=True) if manage_web else None
        web_target = target / "web"
        change_web = manage_web and old_web != web_target
        # Stage the old web root before either public link moves. Some layouts
        # point web through assets, and old sessions still need their hashed files.
        changes = {}
        if change_web:
            changes[BASE / "web-previous"] = old_web
        if old != target:
            changes[link] = target
        if change_web:
            changes[web_link] = web_target
        if not changes:
            verify(component, target)
            return
        previous = BASE / (component + "-previous")
        with ExitStack() as rollback:
            # Take all snapshots under the lock before the first rename. Restore
            # in reverse order, even if one of the rollback operations fails.
            if link in changes:
                _preserve_link(rollback, previous)
            for path in changes:
                _preserve_link(rollback, path)
            for path, destination in changes.items():
                switch(path, destination)
            if component == "host":
                subprocess.run(["systemctl", "restart", "pm-host.service"], check=True)
            _retry_verify(lambda: verify(component, target))
            if link in changes:
                switch(previous, old)
            rollback.pop_all()


def retention_report():
    """Report only. Neither the SSH key nor the deployment job can request deletion."""
    protected = set()
    releases_root = (BASE / "releases").resolve()
    for link in (
        "host",
        "assets",
        "host-previous",
        "assets-previous",
        "web",
        "web-previous",
        "host-blue",
        "host-green",
    ):
        path = BASE / link
        if path.is_symlink():
            resolved = path.resolve(strict=True)
            protected.add(resolved)
            if resolved.parent.parent == releases_root:
                protected.add(resolved.parent)
        elif path.exists() or link in ("host", "assets"):
            raise RuntimeError(f"expected a symlink: {link}")

    releases = [p for p in (BASE / "releases").iterdir()
                if SHA.fullmatch(p.name) and not p.is_symlink() and p.is_dir()]
    backups = [p for p in (BASE / "backups").glob("*.dump")
               if re.fullmatch(r"[0-9]+-[a-f0-9]{40}\.dump", p.name)
               and not p.is_symlink() and p.is_file()]
    # Always retain the three newest of each, even if rollback links are older.
    old = sorted(releases, key=lambda p: p.stat().st_mtime_ns, reverse=True)[3:]
    dumps = sorted(backups, key=lambda p: int(p.name.split("-")[0]), reverse=True)[3:]
    legacy_host_releases = []
    legacy_dir = BASE / "host-releases"
    if legacy_dir.is_dir() and not legacy_dir.is_symlink():
        legacy_entries = [
            p for p in legacy_dir.iterdir()
            if not p.is_symlink() and p.is_dir()
        ]
        legacy_host_releases = [
            p.name
            for p in sorted(legacy_entries, key=lambda p: p.stat().st_mtime_ns, reverse=True)
            if p.resolve() not in protected
        ]
    return {
        "free_bytes": shutil.disk_usage(BASE).free,
        "reserve_bytes": RESERVE_BYTES,
        "review_releases": [p.name for p in old if p.resolve() not in protected],
        "review_backups": [p.name for p in dumps],
        "review_legacy_host_releases": legacy_host_releases,
    }


def receive(command, stream):
    global PUBLIC
    if command.startswith("origin-v1 "):
        origin = validated_production_origin({"production_origin": command.removeprefix("origin-v1 ")})
        require_trusted_origin(origin)
        print("production-origin-v1")
        return
    host = BASE / "host"
    current = read(host / "release.json")["engine"]
    if command == "status" and SHA.fullmatch(current):
        print(current)
        return
    action, previous, sha = command.split()
    if not SHA.fullmatch(sha) or not SHA.fullmatch(previous):
        raise ValueError("invalid release identity")
    target = BASE / "releases" / sha
    if action == "assets":
        with component_lock("host"):
            live_current = read(host / "release.json")["engine"]
            if live_current != sha or host.resolve() != target:
                raise RuntimeError("refusing assets for an inactive host")
            PUBLIC = validated_production_origin(read(target / "release.json"))
            require_trusted_origin(PUBLIC)
            verify("host", target)
        # Host upload and assets cutover are separate commands. Check again before switching.
        check_web_build(target, allow_legacy=True)
        activate("assets", target)
        return
    if action != "host" or previous != current:
        raise RuntimeError("unexpected command or production has advanced")
    with tempfile.TemporaryDirectory(dir=target.parent) as tmp:
        stage = Path(tmp) / sha
        stage.mkdir()
        unpack(stream, stage)
        check_release(stage, sha)
        PUBLIC = validated_production_origin(read(stage / "release.json"))
        require_trusted_origin(PUBLIC)
        host_env = stage / "host.env"
        host_env.write_text(
            f"PROOFMESH_BUILD_COMMIT={sha}\n"
            f"PROOFMESH_INSTALLER_ORIGIN={PUBLIC}\n"
            "PROOFMESH_INSTALLER_CHANNEL=stable\n", encoding="utf-8"
        )
        host_env.chmod(0o644)
        if target.exists():
            # Retry only the same combination, never overwrite a live tree.
            files = {p.relative_to(stage) for p in stage.rglob("*") if p.is_file()}
            existing = {p.relative_to(target) for p in target.rglob("*") if p.is_file()}
            if files != existing or any((stage / p).read_bytes() != (target / p).read_bytes() for p in files):
                raise RuntimeError("different files for existing release")
        # A failed schema check or incomplete backup must not leave a new release.
        if host.resolve() != target:
            check_smoke_identity()
        if current != sha or host.resolve() != target:
            preflight(stage)
            require_space(target.parent)
        if not target.exists():
            stage.rename(target)
    activate("host", target, expected_current=current)


def main():
    if sys.argv[1:] == ["--check-host-consumers"] and "SSH_ORIGINAL_COMMAND" not in os.environ:
        try:
            if _check_host_consumers():
                _verify_host_loopback((BASE / "host").resolve(strict=True))
                print("Host loopback proxy serves the selected release")
            else:
                print("No managed Host loopback consumer detected")
        except (RuntimeError, OSError, ValueError, http.client.HTTPException) as exc:
            sys.exit(str(exc))
        return
    if sys.argv[1:] == ["--check-host-proxy"] and "SSH_ORIGINAL_COMMAND" not in os.environ:
        try:
            slot = _active_host_slot()
            if slot and _check_host_upstream_consistency(slot, BASE / HOST_UPSTREAM_FILE):
                unit = _check_host_proxy(markers=True)
                _verify_host_route((BASE / "host").resolve(strict=True), slot, _check_host_consumers())
                print(f"{unit}: active, marker routing to {slot}")
            else:
                print(f"{_check_host_proxy()}: active, reload supported")
        except (RuntimeError, OSError, ValueError, http.client.HTTPException) as exc:
            sys.exit(str(exc))
        return
    with (BASE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if sys.argv[1:] == ["--retention-report"] and "SSH_ORIGINAL_COMMAND" not in os.environ:
            print(json.dumps(retention_report(), indent=2))
        else:
            receive(os.environ["SSH_ORIGINAL_COMMAND"], sys.stdin.buffer)


if __name__ == "__main__":
    os.umask(0o022)
    main()
