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
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
from urllib.request import Request, urlopen

BASE = Path("/opt/proofmesh/production")
PUBLIC = "https://proofmesh.goldbach.tech"
SMOKE_TOKEN = Path("/etc/proofmesh-smoke/prover.token")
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
PROXY_SERVICE = "caddy.service"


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


def fetch(url, *, timeout=5):
    req = Request(url, headers={"Accept-Encoding": "gzip"})
    with urlopen(req, timeout=timeout) as response:
        if response.url != url:
            raise ValueError("unexpected redirect")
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


def _check_host_upstream_consistency(active_slot, upstream_file):
    try:
        text = upstream_file.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as exc:
        raise RuntimeError(
            f"inconsistent blue/green state: cannot read {upstream_file} while "
            f"{HOST_SLOT_FILE} selects {active_slot}; repair the upstream file before retrying"
        ) from exc
    directives = [
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    ]
    if directives != [_upstream_snippet(active_slot).strip()]:
        raise RuntimeError(
            f"inconsistent blue/green state: {upstream_file.name} does not match "
            f"{HOST_SLOT_FILE}={active_slot}; repair the upstream file before retrying"
        )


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


def _verify_runtime_origin(origin, expected_info):
    runtime = json.loads(fetch(origin + "/api/runtime"))
    if runtime["version"] != expected_info["version"]:
        raise RuntimeError("wrong runtime version")
    if runtime.get("commit") != expected_info["engine"]:
        raise RuntimeError("wrong runtime commit")
    check_cluster(origin)
    if runtime.get("github_login") is not True:
        raise RuntimeError("GitHub login not advertised")


def verify_host_slot(target, slot=None):
    unit = _host_unit(slot)
    pid = subprocess.check_output(
        ["systemctl", "show", unit, "-p", "MainPID", "--value"], text=True
    ).strip()
    if not pid.isdigit() or int(pid) <= 0:
        raise RuntimeError(f"{unit} is not running")
    if not (target / "bin/pm-host").samefile(f"/proc/{pid}/exe"):
        raise RuntimeError(f"{unit} is not running the selected binary")
    _verify_runtime_origin(_host_origin(slot), read(target / "release.json"))


def verify_host_public_runtime(target):
    _verify_runtime_origin(PUBLIC, read(target / "release.json"))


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
        if changed and link == BASE / "host" and os.path.lexists(BASE / ".migration-pending"):
            # The old binary may reject the committed ledger. Preserve the
            # candidate and fence for explicit recovery instead of starting it.
            subprocess.run(["systemctl", "stop", "pm-host.service"], check=True)
            return
        _restore_link(link, saved)
        if changed and restart_host and link == BASE / "host":
            subprocess.run(["systemctl", "restart", "pm-host.service"], check=True)
            subprocess.run(["systemctl", "is-active", "--quiet", "pm-host.service"], check=True)

    rollback.callback(restore)


def _retry_verify(check, *, attempts=10):
    for attempt in range(attempts):
        try:
            check()
            return
        except (OSError, RuntimeError, ValueError, http.client.HTTPException, subprocess.CalledProcessError):
            if attempt == attempts - 1:
                raise
            time.sleep(2)


def _activate_host_blue_green(target, old, active_slot):
    standby_slot = "green" if active_slot == "blue" else "blue"
    link = BASE / "host"
    previous = BASE / "host-previous"
    active_link = BASE / f"host-{active_slot}"
    standby_link = BASE / f"host-{standby_slot}"
    slot_file = BASE / HOST_SLOT_FILE
    upstream_file = BASE / HOST_UPSTREAM_FILE
    active_unit = _host_unit(active_slot)
    standby_unit = _host_unit(standby_slot)

    _check_host_upstream_consistency(active_slot, upstream_file)

    if old == target and active_link.is_symlink() and active_link.resolve(strict=True) == target:
        verify("host", target)
        return

    # Phase 1: Boot and loopback-verify the standby slot without touching live traffic.
    saved_standby_link = _snapshot_link(standby_link)
    try:
        switch(standby_link, target)
        subprocess.run(["systemctl", "restart", standby_unit], check=True)
        _retry_verify(lambda: verify_host_slot(target, standby_slot))
    except BaseException:
        subprocess.run(["systemctl", "stop", standby_unit], check=False)
        _restore_link(standby_link, saved_standby_link)
        raise

    # Phase 2: Enable the standby for reboot safety, switch Caddy upstream gracefully to
    # it, commit the slot state, and verify on PUBLIC. The active unit stays enabled until
    # the public verification has passed.
    saved_upstream, upstream_mode = _snapshot_file(upstream_file)
    saved_slot, slot_mode = _snapshot_file(slot_file)
    saved_host_link = _snapshot_link(link)
    saved_previous_link = _snapshot_link(previous)
    caddy_switch_attempted = False
    standby_enable_attempted = False
    standby_enabled = False
    active_disable_attempted = False

    try:
        standby_enable_attempted = True
        subprocess.run(["systemctl", "enable", standby_unit], check=True)
        standby_enabled = True
        _write_file_atomic(upstream_file, _upstream_snippet(standby_slot))
        caddy_switch_attempted = True
        subprocess.run(["systemctl", "reload", PROXY_SERVICE], check=True)
        _write_file_atomic(slot_file, standby_slot + "\n")
        switch(link, target)
        _retry_verify(lambda: verify_host_public(target))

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
        try:
            subprocess.run(["systemctl", "is-active", "--quiet", active_unit], check=True)
            verify_host_slot(old, active_slot)
            _restore_file(upstream_file, saved_upstream, upstream_mode)
            subprocess.run(["systemctl", "reload", PROXY_SERVICE], check=True)
            _retry_verify(lambda: verify_host_public_runtime(old), attempts=3)
            traffic_restored = True
            _restore_file(slot_file, saved_slot, slot_mode)
            _restore_link(link, saved_host_link)
            _restore_link(previous, saved_previous_link)
            if standby_enable_attempted or active_disable_attempted:
                subprocess.run(["systemctl", "enable", active_unit], check=True)
        except BaseException as rollback_exc:
            if caddy_switch_attempted and not traffic_restored:
                # Caddy may still hold the standby upstream; keep host-upstream.caddy aligned
                # with the live standby slot and never stop or unlink standby.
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
        subprocess.run(["systemctl", "stop", standby_unit], check=False)
        _restore_link(standby_link, saved_standby_link)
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


def pending_window(action, previous, sha):
    pending = BASE / ".migration-pending"
    if not os.path.lexists(pending):
        return None
    if pending.is_symlink() or not pending.is_file():
        raise RuntimeError("invalid window state")
    state = read(pending)
    if (state["phase"] != "ready" or state["target"] != sha
            or previous != (sha if action == "assets" else state["previous"])
            or _active_host_slot() is not None
            or not (BASE / "production-drain").is_file()
            or (BASE / "production-drain").is_symlink()
            or read(BASE / "production-drain") != {"target": sha}
            or time.time() >= state["expires_at"]):
        raise RuntimeError("production migration is pending recovery or targets a different release")
    return state


def verify_window_artifacts(state, path):
    if state is not None:
        for name, key in (("bin/pm-host", "host_sha256"), ("manifest.json", "manifest_sha256")):
            with (path / name).open("rb") as f:
                if hashlib.file_digest(f, "sha256").hexdigest() != state[key]:
                    raise RuntimeError("release differs from approved migration")


def receive(command, stream):
    host = BASE / "host"
    current = read(host / "release.json")["engine"]
    if command == "status" and SHA.fullmatch(current):
        print(current)
        return
    action, previous, sha = command.split()
    if not SHA.fullmatch(sha) or not SHA.fullmatch(previous):
        raise ValueError("invalid release identity")
    target = BASE / "releases" / sha
    state = pending_window(action, previous, sha)
    if action == "assets":
        verify_window_artifacts(state, target)
        with component_lock("host"):
            live_current = read(host / "release.json")["engine"]
            if live_current != sha or host.resolve() != target:
                raise RuntimeError("refusing assets for an inactive host")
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
        verify_window_artifacts(state, stage)
        host_env = stage / "host.env"
        host_env.write_text(f"PROOFMESH_BUILD_COMMIT={sha}\n", encoding="utf-8")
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
    if state is not None and pending_window(action, previous, sha) != state:
        raise RuntimeError("migration window changed before activation")
    activate("host", target, expected_current=current)


if __name__ == "__main__":
    os.umask(0o022)
    with (BASE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if sys.argv[1:] == ["--retention-report"] and "SSH_ORIGINAL_COMMAND" not in os.environ:
            print(json.dumps(retention_report(), indent=2))
        else:
            receive(os.environ["SSH_ORIGINAL_COMMAND"], sys.stdin.buffer)
