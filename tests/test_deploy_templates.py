"""Check active deployment templates and the public Caddy routing contract."""

import hashlib
from http.client import HTTPConnection
import os
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tarfile
from tempfile import TemporaryDirectory
from urllib.request import urlretrieve

import pytest

DEPLOY = Path(__file__).resolve().parents[1] / "deploy"
CADDY_ARCHIVE = "caddy_2.11.9_linux_amd64.tar.gz"
CADDY_URL = f"https://github.com/caddyserver/caddy/releases/download/v2.11.9/{CADDY_ARCHIVE}"
CADDY_SHA256 = "5b8cb7faf8726a2028ad96a66e54e6e81e8f361bc6175e5d22bbd997cc5177fb"


def test_deployment_templates_are_sqlite_free():
    templates = sorted(DEPLOY.glob("*.example"))
    assert templates
    for template in templates:
        for number, line in enumerate(template.read_text(encoding="utf-8").splitlines(), 1):
            assert "sqlite" not in line.lower(), f"{template.name}:{number}: {line}"


def caddy_binary(tmp_path):
    binary = os.environ.get("CADDY_BIN") or shutil.which("caddy")
    if binary:
        return binary
    if os.getenv("GITHUB_ACTIONS") != "true" or platform.machine() != "x86_64":
        pytest.skip("set CADDY_BIN to run the public proxy test locally")

    archive = tmp_path / CADDY_ARCHIVE
    urlretrieve(CADDY_URL, archive)
    assert hashlib.sha256(archive.read_bytes()).hexdigest() == CADDY_SHA256
    with tarfile.open(archive) as release:
        binary = tmp_path / "caddy"
        with release.extractfile("caddy") as source, binary.open("wb") as target:
            shutil.copyfileobj(source, target)
    binary.chmod(0o700)
    return binary


@pytest.mark.skipif(platform.system() != "Linux", reason="the Caddy smoke test uses Unix sockets")
def test_public_caddy_denies_metrics(tmp_path):
    caddy = caddy_binary(tmp_path)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    # Keep Unix socket paths within the platform length limit.
    with TemporaryDirectory() as sockets:
        environment = {
            **os.environ,
            "CADDY_ADMIN": f"unix/{sockets}/admin.sock",
            "XDG_CONFIG_HOME": str(tmp_path / "config"),
            "XDG_DATA_HOME": str(tmp_path / "data"),
            "PROOFMESH_DOMAIN": f"http://127.0.0.1:{port}",
            # Forwarding to either missing socket would return HTTP 502.
            "PROOFMESH_ENGINE_UPSTREAM": f"unix/{sockets}/engine.sock",
            "PROOFMESH_WEB_UPSTREAM": f"unix/{sockets}/web.sock",
        }
        subprocess.run(
            [caddy, "start", "--config", DEPLOY / "Caddyfile.example", "--adapter", "caddyfile"],
            env=environment, check=True, timeout=15,
        )
        connection = HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            connection.request("GET", "/metrics")
            assert connection.getresponse().status in (403, 404)
        finally:
            connection.close()
            subprocess.run(
                [caddy, "stop", "--address", environment["CADDY_ADMIN"]],
                env=environment, check=True, timeout=15,
            )
