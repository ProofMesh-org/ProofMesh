"""Production invariants, with a disposable filesystem and no deployment access."""
import gzip
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

import pytest
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "deploy/production"))
import plan
if sys.platform != "win32":
    import receive
sys.path.pop(0)

ROOT = Path(__file__).resolve().parents[1]
linux = pytest.mark.skipif(sys.platform == "win32", reason="Linux forced SSH command")


@linux
def test_staging_worker_self_check_runs_as_service_user():
    script = (ROOT / "deploy/proofmesh-host-deploy.sh").read_text()
    check = script[script.index("worker_ver="):script.index("# 2. Run")]
    # Exercise the actual shell assignment without requiring root or an installed Worker.
    harness = """
        set -euo pipefail
        SERVICE_USER=proofmesh
        VENV_PYTHON=probe
        stage='/fixture stage'
        probe() { printf '%s\\n' "${role:-receiver}" "$@"; return "$status"; }
        runuser() {
            [[ $1 == -u && $3 == -- ]] || return 2
            local role=$2
            shift 3
            "$@"
        }
        status=$1
    """ + check
    result = subprocess.run(["bash", "-c", harness, "check", "0"], capture_output=True, text=True, check=True)
    assert result.stdout.splitlines() == [
        "    worker.pyz version=proofmesh", "-I", "/fixture stage/worker/worker.pyz", "--version",
    ]
    assert subprocess.run(["bash", "-c", harness, "check", "17"]).returncode == 17


@linux
def test_cluster_gate_retries_only_one_timeout(monkeypatch):
    origin = "https://host.test"
    replies = iter([TimeoutError(), b"{}", TimeoutError(), TimeoutError(), b"invalid"])

    def fetch(url, *, timeout):
        assert timeout == 30
        assert url == origin + "/api/cluster/live?public=1"
        result = next(replies)
        if isinstance(result, TimeoutError):
            raise result
        return result

    monkeypatch.setattr(receive, "fetch", fetch)
    receive.check_cluster(origin)
    with pytest.raises(TimeoutError):
        receive.check_cluster(origin)
    with pytest.raises(json.JSONDecodeError):
        receive.check_cluster(origin)


@linux
def test_fetch_requests_and_decompresses_gzip(monkeypatch):
    seen = []

    class FakeResponse(io.BytesIO):
        def __init__(self, url, data, encoding=None):
            super().__init__(data)
            self.url = url
            self.headers = {"Content-Encoding": encoding} if encoding else {}

        def __enter__(self):
            return self

        def __exit__(self, *args):
            return False

    replies = iter([
        (gzip.compress(b'{"ok":true}'), "gzip"),
        (b"plain-bytes", None),
    ])

    def fake_urlopen(request, timeout):
        seen.append((request.full_url, request.get_header("Accept-encoding"), timeout))
        data, encoding = next(replies)
        return FakeResponse(request.full_url, data, encoding)

    monkeypatch.setattr(receive, "urlopen", fake_urlopen)
    assert receive.fetch("https://host.test/api/cluster/live?public=1", timeout=12) == b'{"ok":true}'
    assert receive.fetch("https://host.test/api/runtime", timeout=5) == b"plain-bytes"
    assert seen == [
        ("https://host.test/api/cluster/live?public=1", "gzip", 12),
        ("https://host.test/api/runtime", "gzip", 5),
    ]


def test_production_contract():
    pins = plan.plan(ROOT)
    assert pins["image"].endswith((ROOT / "deploy/verifier/release-tag").read_text().strip())
    workflow = yaml.load((ROOT / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    assert workflow["on"]["push"]["branches"] == ["main"]
    assert workflow["permissions"] == {"contents": "read"}
    jobs = workflow["jobs"]
    assert jobs["publish"]["environment"] == "production"
    assert "github.event_name == 'push'" in jobs["publish"]["if"]
    assert "release-gate" in jobs["publish"]["needs"]
    assert set(jobs["release-gate"]["needs"]) == {"core", "rust", "integration", "web"}
    assert set(jobs["integration"]["needs"]) == {"plan", "host", "client"}


def test_version_drift_blocks_release(tmp_path):
    for name, data in {
        "pyproject.toml": '[project]\nversion = "3.1.0"',
        "rust/Cargo.toml": '[workspace.package]\nversion = "3.1.0"',
        "proofmesh/__init__.py": '__version__ = "3.1.0"',
        "rust/crates/pm-domain/src/lib.rs": 'pub const HOST_VERSION: &str = "3.1.0";',
    }.items():
        path = tmp_path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)
    assert plan.release_version(tmp_path) == "3.1.0"
    path.write_text('pub const HOST_VERSION: &str = "3.0.0";')
    with pytest.raises(ValueError, match="does not advertise"):
        plan.release_version(tmp_path)


@linux
@pytest.mark.parametrize("component", ["assets", "host"])
def test_failed_switch_restores_only_affected_link(tmp_path, monkeypatch, component):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    old = tmp_path / "previous"
    old.mkdir()
    for name in ("host", "assets"):
        (tmp_path / name).symlink_to(old)
    calls = []
    monkeypatch.setattr(subprocess, "run", lambda args, check: calls.append(args))
    monkeypatch.setattr(receive.time, "sleep", lambda _: None)

    def broken(*args):
        raise RuntimeError("unhealthy")

    monkeypatch.setattr(receive, "verify", broken)
    with pytest.raises(RuntimeError, match="unhealthy"):
        receive.activate(component, tmp_path / "new")
    assert (tmp_path / "host").resolve() == (tmp_path / "assets").resolve() == old
    restarts = [cmd for cmd in calls if cmd[1] == "restart"]
    assert len(restarts) == (2 if component == "host" else 0)


@linux
def test_schema_mismatch_stops_before_backup_or_switch(monkeypatch, tmp_path):
    manifest = ROOT / "proofmesh/schema/sql/manifest.json"
    (tmp_path / "manifest.json").write_bytes(manifest.read_bytes())
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "0|base-ddl|\n")
    monkeypatch.setattr(subprocess, "run", lambda *a, **kw: pytest.fail("unexpected side effect"))
    with pytest.raises(RuntimeError, match="schema mismatch"):
        receive.preflight(tmp_path)


@linux
def test_reject_stale_host_and_assets(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    (tmp_path / "host").mkdir()
    (tmp_path / "host/release.json").write_text(json.dumps({"engine": "a"*40}))
    for action in ("host", "assets"):
        with pytest.raises(RuntimeError):
            receive.receive(f"{action} {'b'*40} {'c'*40}", io.BytesIO())


@linux
def test_host_archive_accepts_build_sidecar_only(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    for extra in ("pm-host.sha256", "unexpected"):
        stream = io.BytesIO()
        with tarfile.open(fileobj=stream, mode="w:gz") as archive:
            for name in ("pm-host", extra):
                item = tarfile.TarInfo("./bin/" + name)
                item.size = len(name)
                archive.addfile(item, io.BytesIO(name.encode()))
        stream.seek(0)
        dest = tmp_path / extra
        dest.mkdir()
        if extra == "unexpected":
            with pytest.raises(ValueError, match="unexpected release entry"):
                receive.unpack(stream, dest)
        else:
            receive.unpack(stream, dest)
            assert os.access(dest / "bin/pm-host", os.X_OK)
            assert not os.access(dest / "bin/pm-host.sha256", os.X_OK)


@linux
@pytest.mark.parametrize("name", ["../outside", "/outside", "web/link"])
def test_reject_archive_escape(tmp_path, name, monkeypatch):
    monkeypatch.setattr(receive, "require_space", lambda *_: None)
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
        item = tarfile.TarInfo(name)
        if name == "web/link":
            item.type = tarfile.SYMTYPE
            item.linkname = "/"
        archive.addfile(item)
    stream.seek(0)
    with pytest.raises(ValueError):
        receive.unpack(stream, tmp_path)

@linux
def test_mcp_gate_demands_draft_tools_without_claiming(monkeypatch, tmp_path):
    def run(command, **kwargs):
        assert command[:3] == ["runuser", "-u", "proofmesh-smoke"]
        methods = [json.loads(line)["method"] for line in kwargs["input"].splitlines()]
        assert methods == ["initialize", "tools/list"]
        return subprocess.CompletedProcess(command, 0, '{"id":1,"result":{}}\n{"id":2,"result":{"tools":[]}}')

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(RuntimeError, match="public MCP"):
        receive.check_mcp(tmp_path)


@linux
def test_low_space_blocks_archive_before_reading(monkeypatch, tmp_path):
    from types import SimpleNamespace

    free = receive.RESERVE_BYTES + receive.MAX_RELEASE_BYTES - 1
    monkeypatch.setattr(receive.shutil, "disk_usage", lambda _: SimpleNamespace(free=free))
    with pytest.raises(RuntimeError, match="insufficient space"):
        receive.unpack(io.BytesIO(), tmp_path)
    assert not list(tmp_path.iterdir())


@linux
@pytest.mark.parametrize("failure", ["space", "dump", "sync", "catalog", None])
def test_only_complete_backups_are_published(tmp_path, monkeypatch, failure):
    from types import SimpleNamespace

    monkeypatch.setattr(receive, "BASE", tmp_path)
    stage = tmp_path / ("a" * 40)
    stage.mkdir()
    (stage / "manifest.json").write_text(json.dumps({
        "baseline": {"version": 0, "name": "base-ddl", "checksum": ""}, "migrations": []
    }))
    results = iter(["0|base-ddl|\n", "1024\n"])
    monkeypatch.setattr(subprocess, "check_output", lambda *args, **kwargs: next(results))
    free = [receive.RESERVE_BYTES + 2048]
    monkeypatch.setattr(receive.shutil, "disk_usage", lambda _: SimpleNamespace(free=free[0]))
    popen = subprocess.Popen

    def dump(args, **kwargs):
        assert args[0] == "pg_dump"
        if failure == "space":
            free[0] = receive.RESERVE_BYTES
        code = "print('fixture')" + ("; raise SystemExit(1)" if failure == "dump" else "")
        return popen([sys.executable, "-c", code], **kwargs)

    def catalog(args, **kwargs):
        assert args[:2] == ["pg_restore", "--list"]
        if failure == "catalog":
            raise subprocess.CalledProcessError(1, args)

    if failure == "sync":
        def fail_sync(fd):
            raise OSError("backup sync failed")
        monkeypatch.setattr(os, "fsync", fail_sync)

    monkeypatch.setattr(subprocess, "Popen", dump)
    monkeypatch.setattr(subprocess, "run", catalog)
    if failure:
        with pytest.raises((RuntimeError, subprocess.CalledProcessError, OSError)):
            receive.preflight(stage)
        assert not list((tmp_path / "backups").iterdir())
    else:
        receive.preflight(stage)
        snapshot, = (tmp_path / "backups").glob("*.dump")
        assert snapshot.stat().st_mode & 0o777 == 0o600
        assert snapshot.read_text() == "fixture\n"


@linux
def test_retention_report_keeps_separate_rollback_targets_and_newest_three(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    releases = tmp_path / "releases"
    backups = tmp_path / "backups"
    releases.mkdir()
    backups.mkdir()
    for index in range(8):
        sha = f"{index:040x}"
        directory = releases / sha
        directory.mkdir()
        os.utime(directory, (index, index))
        (backups / f"{index}-{sha}.dump").touch()
    for index, name in enumerate(("host", "assets", "host-previous", "assets-previous")):
        (tmp_path / name).symlink_to(releases / f"{index:040x}")
    (releases / ("f" * 40)).symlink_to(tmp_path)
    (backups / "manual.dump").touch()
    report = receive.retention_report()
    assert report["review_releases"] == [f"{4:040x}"]
    assert len(report["review_backups"]) == 5
    assert len(list(backups.iterdir())) == 9
    assert len(list(releases.iterdir())) == 9


@linux
def test_preflight_failure_leaves_no_release_or_switched_links(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    old = "a" * 40
    new = "b" * 40
    (tmp_path / "host").mkdir()
    (tmp_path / "host/release.json").write_text(json.dumps({"engine": old}))
    (tmp_path / "releases").mkdir()
    monkeypatch.setattr(receive, "unpack", lambda *_: None)
    monkeypatch.setattr(receive, "check_release", lambda *_: None)

    def fail(stage):
        assert stage.name == new
        assert not (tmp_path / "releases" / new).exists()
        raise RuntimeError("backup interrupted")

    with pytest.raises(RuntimeError, match="smoke token"):
        monkeypatch.setattr(receive, "SMOKE_TOKEN", tmp_path / "missing.token")
        receive.receive(f"host {old} {new}", io.BytesIO())
    assert not list((tmp_path / "releases").iterdir())
    monkeypatch.setattr(receive, "check_smoke_identity", lambda: None)
    monkeypatch.setattr(receive, "preflight", fail)
    with pytest.raises(RuntimeError, match="backup interrupted"):
        receive.receive(f"host {old} {new}", io.BytesIO())
    assert not list((tmp_path / "releases").iterdir())
    assert receive.read(tmp_path / "host/release.json")["engine"] == old


@linux
def test_old_profile_and_v3_artifacts_cannot_cross_channels(tmp_path, monkeypatch):
    monkeypatch.setattr(receive, "BASE", tmp_path)
    legacy = tmp_path / "legacy-client"
    candidate = tmp_path / "candidate"
    client = candidate / "client"
    legacy.mkdir()
    client.mkdir(parents=True)
    (candidate / "web").mkdir()
    (candidate / "web/index.html").write_bytes(b"home")
    served = {"/": b"home"}
    for name in receive.CLIENT_FILES:
        old = f"v2-{name}".encode()
        if name == "client-bundle.json":
            old = b'{"client_version":"2.15.0"}'
        if name.startswith("install."):
            old = b"__ORIGIN__/client.pyz"
        (legacy / name).write_bytes(old)
        served["/" + name] = old.replace(b"__ORIGIN__", receive.PUBLIC.encode())
        served["/client/v3/" + name] = f"v3-{name}".encode()
        (client / name).write_bytes(served["/client/v3/" + name])

    monkeypatch.setattr(receive, "fetch", lambda url: served[url.removeprefix(receive.PUBLIC)])
    receive.verify("assets", candidate)
    for name in receive.CLIENT_FILES:
        with monkeypatch.context() as changed:
            changed.setitem(served, "/" + name, served["/client/v3/" + name])
            with pytest.raises(RuntimeError, match="production content mismatch"):
                receive.verify("assets", candidate)


@linux
def test_github_gate_requires_session_callback_and_public_redirect(monkeypatch):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread
    from urllib.error import HTTPError
    from urllib.parse import urlencode
    import secrets

    state = secrets.token_urlsafe()
    params = {
        "state": state, "client_id": secrets.token_hex(8),
        "code_challenge_method": "S256", "code_challenge": secrets.token_urlsafe(),
        "redirect_uri": receive.PUBLIC + "/auth/github/callback",
    }
    statuses = {"/auth/github/session": 200, "/auth/github/callback": 403}

    class Login(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            if self.path == "/auth/github/start":
                self.send_response(302)
                self.send_header("Location", "https://github.com/login/oauth/authorize?" + urlencode(params))
                self.send_header("Set-Cookie", f"__Host-proofmesh_state={state}; Secure; Path=/; HttpOnly")
                self.end_headers()
                return
            self.send_response(statuses.get(self.path, 200))
            self.end_headers()
            if self.path == "/api/github/join":
                self.wfile.write(b'{"open_registration":true}')
            elif self.path == "/auth/github/session":
                self.wfile.write(b'{"login":null,"bound":false}')

    with HTTPServer(("127.0.0.1", 0), Login) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            receive.check_github(origin)
            with monkeypatch.context() as changed:
                changed.setitem(statuses, "/auth/github/session", 404)
                with pytest.raises(HTTPError):
                    receive.check_github(origin)
            with monkeypatch.context() as changed:
                changed.setitem(statuses, "/auth/github/callback", 404)
                with pytest.raises(RuntimeError, match="callback"):
                    receive.check_github(origin)
            params["redirect_uri"] = "https://staging.example/auth/github/callback"
            with pytest.raises(RuntimeError, match="redirect"):
                receive.check_github(origin)
        finally:
            server.shutdown()
            thread.join()


def test_refresh_toolkit_snapshot_rollback_restores_healthy_previous_and_rejects_corrupt(tmp_path):
    """#725 1A/1D: a corrupt previous snapshot must not replace the live one."""
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("bash is required for the shell refresh drill")
    bin_dir = tmp_path / "fake-bin"
    bin_dir.mkdir()
    cargo = bin_dir / "cargo"
    cargo.write_text(
        """#!/usr/bin/env bash
set -euo pipefail
out=""
snap=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --snapshot) snap="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [[ -z "$snap" || ! -f "$snap" ]]; then
  echo "fake cargo: missing snapshot" >&2
  exit 1
fi
if ! grep -q '"revision":"[0-9a-f]\\{40\\}"' "$snap"; then
  echo "fake cargo: invalid snapshot" >&2
  exit 1
fi
printf '{"ok":true}\\n' > "$out"
""",
        encoding="utf-8",
    )
    cargo.chmod(0o755)
    out = tmp_path / "toolkit-catalog.json"
    previous = Path(str(out) + ".prev")
    revision = "a" * 40
    healthy = json.dumps(
        {"schema_version": 2, "revision": revision, "entries": []},
        separators=(",", ":"),
    )
    out.write_text(
        json.dumps(
            {"schema_version": 2, "revision": "b" * 40, "entries": []},
            separators=(",", ":"),
        ),
        encoding="utf-8",
    )
    previous.write_text(healthy, encoding="utf-8")
    env = os.environ.copy()
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    script = ROOT / "scripts" / "refresh_toolkit_snapshot.sh"
    result = subprocess.run(
        [bash, str(script), "--rollback", str(out)],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert out.read_text(encoding="utf-8") == healthy
    current = out.read_text(encoding="utf-8")
    previous.write_text("{broken", encoding="utf-8")
    result = subprocess.run(
        [bash, str(script), "--rollback", str(out)],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode != 0
    assert out.read_text(encoding="utf-8") == current


@linux
def test_refresh_toolkit_snapshot_rollback_publishes_validated_candidate(tmp_path):
    """A concurrent backup update must not change the validated rollback bytes."""
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("bash is required for the shell refresh drill")
    bin_dir = tmp_path / "fake-bin"
    bin_dir.mkdir()
    cargo = bin_dir / "cargo"
    cargo.write_text(
        """#!/usr/bin/env bash
set -euo pipefail
out=""
snap=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --snapshot) snap="$2"; shift 2 ;;
    *) shift ;;
  esac
done
expected='{"schema_version":2,"revision":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","entries":[]}'
[[ "$(cat "$snap")" == "$expected" ]] || exit 1
printf '{"validated":"A"}\\n' > "$out"
backup="${snap%%.candidate.*}.prev"
printf '{"schema_version":2,"revision":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","entries":[]}\\n' > "$backup"
""",
        encoding="utf-8",
    )
    cargo.chmod(0o755)
    out = tmp_path / "toolkit-catalog.json"
    previous = Path(str(out) + ".prev")
    healthy = '{"schema_version":2,"revision":"' + "a" * 40 + '","entries":[]}\n'
    previous.write_text(healthy, encoding="utf-8")
    env = os.environ.copy()
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    script = ROOT / "scripts" / "refresh_toolkit_snapshot.sh"
    result = subprocess.run(
        [bash, str(script), "--rollback", str(out)],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stderr
    assert out.read_text(encoding="utf-8") == healthy
    health = Path(str(out).replace(".json", "_health.json"))
    assert health.read_text(encoding="utf-8") == '{"validated":"A"}\n'


def _concurrent_fake_cargo(tmp_path):
    """Fake cargo for two overlapping refresh/rollback invocations."""
    bin_dir = tmp_path / "fake-bin"
    bin_dir.mkdir(exist_ok=True)
    cargo = bin_dir / "cargo"
    cargo.write_text(
        """#!/usr/bin/env bash
set -euo pipefail
sleep 0.4
out=""
snap=""
revision=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --snapshot) snap="$2"; shift 2 ;;
    --revision) revision="$2"; shift 2 ;;
    --expected-revision|--toolkit-dir|--source-repo) shift 2 ;;
    *) shift ;;
  esac
done
if [[ -n "$snap" ]]; then
  [[ -f "$snap" ]] || { echo "fake cargo: missing snapshot" >&2; exit 1; }
  printf '{"ok":true}\\n' > "$out"
else
  printf '{"schema_version":2,"revision":"%s","entries":[]}\\n' "$revision" > "$out"
fi
""",
        encoding="utf-8",
    )
    cargo.chmod(0o755)
    return bin_dir


def test_refresh_toolkit_snapshot_concurrent_rollbacks_use_unique_temp_paths(tmp_path):
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("bash is required for the shell refresh drill")
    bin_dir = _concurrent_fake_cargo(tmp_path)
    out = tmp_path / "toolkit-catalog.json"
    previous = Path(str(out) + ".prev")
    revision = "a" * 40
    healthy = json.dumps(
        {"schema_version": 2, "revision": revision, "entries": []},
        separators=(",", ":"),
    )
    out.write_text(
        json.dumps(
            {"schema_version": 2, "revision": "b" * 40, "entries": []},
            separators=(",", ":"),
        ),
        encoding="utf-8",
    )
    previous.write_text(healthy, encoding="utf-8")
    env = os.environ.copy()
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    script = ROOT / "scripts" / "refresh_toolkit_snapshot.sh"
    processes = [
        subprocess.Popen(
            [bash, str(script), "--rollback", str(out)],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for _ in range(2)
    ]
    results = [process.communicate(timeout=60) for process in processes]
    assert [process.returncode for process in processes] == [0, 0], results
    assert out.read_text(encoding="utf-8") == healthy
    leftovers = [path.name for path in tmp_path.iterdir() if "rollback." in path.name or "candidate." in path.name]
    assert leftovers == []


def test_refresh_toolkit_snapshot_concurrent_refreshes_use_unique_temp_paths(tmp_path):
    bash = shutil.which("bash")
    if bash is None:
        pytest.skip("bash is required for the shell refresh drill")
    bin_dir = _concurrent_fake_cargo(tmp_path)
    git_exe = shutil.which("git")
    if git_exe is None:
        pytest.skip("git is required for the refresh drill")
    out = tmp_path / "toolkit-catalog.json"
    out.write_text(
        json.dumps(
            {"schema_version": 2, "revision": "b" * 40, "entries": []},
            separators=(",", ":"),
        ),
        encoding="utf-8",
    )
    toolkit_dir = tmp_path / "toolkit"
    toolkit_dir.mkdir()
    kits = [
        "VaughanHeathBrownKitCore",
        "LargeSieveDispersionKitCore",
        "ReflectedCorrelationKitCore",
        "VaughanLargeSieveBridgeKitCore",
        "HeathBrownIdentityKitCore",
        "HarmanBuchstabSieveKitCore",
        "TrilinearBilinearDispersionKitCore",
        "BombieriVinogradovLevelKitCore",
        "SiegelWalfiszMajorArcKitCore",
    ]
    (toolkit_dir / "docs" / "catalog.d").mkdir(parents=True)
    (toolkit_dir / "lean" / "GoldbachCircleToolkit").mkdir(parents=True)
    for kit in kits:
        (toolkit_dir / "docs" / "catalog.d" / f"{kit}.json").write_text("{}", encoding="utf-8")
        (toolkit_dir / "lean" / "GoldbachCircleToolkit" / f"{kit}.lean").write_text(
            "-- fixture\n", encoding="utf-8"
        )
    subprocess.run([git_exe, "init", "-q", str(toolkit_dir)], check=True)
    subprocess.run(
        [git_exe, "-C", str(toolkit_dir), "add", "."], check=True
    )
    subprocess.run(
        [
            git_exe, "-C", str(toolkit_dir),
            "-c", "user.name=Refresh Test", "-c", "user.email=refresh@test.invalid",
            "commit", "-q", "-m", "fixture nine kits",
        ],
        check=True,
    )
    subprocess.run([git_exe, "-C", str(toolkit_dir), "branch", "-M", "main"], check=True)
    revision = subprocess.run(
        [git_exe, "-C", str(toolkit_dir), "rev-parse", "HEAD"],
        capture_output=True, text=True, check=True,
    ).stdout.strip()
    subprocess.run(
        [git_exe, "-C", str(toolkit_dir), "remote", "add", "upstream", str(toolkit_dir)],
        check=True,
    )
    env = os.environ.copy()
    env["PATH"] = str(bin_dir) + os.pathsep + env.get("PATH", "")
    env["TOOLKIT_DIR"] = str(toolkit_dir)
    env["TOOLKIT_REMOTE"] = "upstream"
    env["TOOLKIT_BRANCH"] = "main"
    script = ROOT / "scripts" / "refresh_toolkit_snapshot.sh"
    processes = [
        subprocess.Popen(
            [bash, str(script), str(out), revision],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for _ in range(2)
    ]
    results = [process.communicate(timeout=60) for process in processes]
    assert [process.returncode for process in processes] == [0, 0], results
    live = json.loads(out.read_text(encoding="utf-8"))
    assert live["revision"] == revision
    backups = list(tmp_path.glob("toolkit-catalog.json.prev*"))
    for backup in backups:
        assert json.loads(backup.read_text(encoding="utf-8"))["schema_version"] == 2
    leftovers = [
        path.name
        for path in tmp_path.iterdir()
        if ".tmp." in path.name or ".candidate." in path.name or ".rollback." in path.name
    ]
    assert leftovers == []


def _write_deploy_stub(path: Path, contents: str) -> None:
    path.write_text(contents)
    path.chmod(0o755)


def _run_failed_staging_deploy(
    tmp_path: Path, prior_target: Path | None
) -> tuple[Path, subprocess.CompletedProcess[bytes]]:
    base_dir = tmp_path / "proofmesh"
    bin_dir = base_dir / "bin"
    worker_dir = base_dir / "worker"
    bin_dir.mkdir(parents=True)
    (worker_dir / "releases").mkdir(parents=True)

    if prior_target is not None:
        prior_target.write_text("old pm-host")
        prior_target.chmod(0o755)
        (bin_dir / "pm-host").symlink_to(prior_target)

    fake_commands = tmp_path / "fake-commands"
    fake_commands.mkdir()
    _write_deploy_stub(
        fake_commands / "install",
        """#!/usr/bin/env bash
set -eu
source="${@: -2:1}"
destination="${@: -1}"
cp "$source" "$destination"
chmod 0755 "$destination" 2>/dev/null || true
""",
    )
    _write_deploy_stub(fake_commands / "chown", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(fake_commands / "su", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(fake_commands / "runuser", '#!/bin/sh\nshift 3\nexec "$@"\n')
    _write_deploy_stub(fake_commands / "systemctl", "#!/bin/sh\nexit 1\n")
    _write_deploy_stub(fake_commands / "journalctl", "#!/bin/sh\nexit 0\n")
    _write_deploy_stub(
        fake_commands / "python",
        "#!/bin/sh\nprintf '%s\\n' 'worker-test-version'\n",
    )

    server_env = tmp_path / "server.env"
    host_env = tmp_path / "host.env"
    server_env.write_text("DATABASE_URL=unused\n")
    host_env.write_text("")
    fake_python = base_dir / "venv" / "bin" / "python"
    fake_python.parent.mkdir(parents=True)
    shutil.copy2(fake_commands / "python", fake_python)
    fake_python.chmod(0o755)

    archive_root = tmp_path / "archive"
    (archive_root / "bin").mkdir(parents=True)
    (archive_root / "worker").mkdir()
    staged_binary = archive_root / "bin" / "pm-host"
    staged_binary.write_text("candidate pm-host")
    staged_binary.chmod(0o755)
    worker = archive_root / "worker" / "worker.pyz"
    worker.write_text("candidate worker")
    (archive_root / "worker" / "worker-bundle.json").write_text("{}\n")
    (archive_root / "worker" / "worker.pyz.sha256").write_text(
        subprocess.check_output(["sha256sum", "worker.pyz"], cwd=archive_root / "worker", text=True)
    )
    (archive_root / "bin" / "pm-host.sha256").write_text(
        subprocess.check_output(["sha256sum", "pm-host"], cwd=archive_root / "bin", text=True)
    )
    archive = tmp_path / "release.tar.gz"
    subprocess.run(["tar", "-czf", str(archive), "-C", str(archive_root), "bin", "worker"], check=True)

    deployed_script = tmp_path / "proofmesh-host-deploy.sh"
    script_text = (ROOT / "deploy" / "proofmesh-host-deploy.sh").read_text()
    for old, new in {
        'BASE_DIR="/opt/proofmesh"': f'BASE_DIR={base_dir.as_posix()!r}',
        'VENV_PYTHON="${BASE_DIR}/venv/bin/python"': 'VENV_PYTHON="${BASE_DIR}/venv/bin/python"',
        'SERVER_ENV="/etc/proofmesh/server.env"': f'SERVER_ENV={server_env.as_posix()!r}',
        'HOST_ENV="/etc/proofmesh/pm-host.env"': f'HOST_ENV={host_env.as_posix()!r}',
    }.items():
        script_text = script_text.replace(old, new)
    _write_deploy_stub(deployed_script, script_text)

    result = subprocess.run(
        [str(deployed_script), "abcdef123456"],
        input=archive.read_bytes(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "PATH": f"{fake_commands}{os.pathsep}{os.environ['PATH']}"},
        check=False,
    )
    return bin_dir / "pm-host", result


@linux
def test_failed_first_install_removes_candidate_symlink(tmp_path):
    live_link, result = _run_failed_staging_deploy(tmp_path, prior_target=None)

    assert result.returncode != 0
    assert not live_link.exists()
    assert not live_link.is_symlink()


@linux
def test_failed_upgrade_restores_previous_binary_symlink(tmp_path):
    old_binary = tmp_path / "proofmesh" / "bin" / "pm-host-old"
    live_link, result = _run_failed_staging_deploy(tmp_path, prior_target=old_binary)

    assert result.returncode != 0
    assert live_link.is_symlink()
    assert live_link.resolve() == old_binary
