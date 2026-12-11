"""Deployment templates and docs must describe one coherent topology.

`deploy/Caddyfile.example` proxies every Host path to the Rust `pm-host`
listener; `deploy/pm-host.env.example` pins that listener with
`PROOFMESH_RUST_BIND`. The Python HTTP Host was retired (#387), so the two must
name the same address, no template may hard-code an upstream, and the docs must
not cite the retired `:8765` listener; deploy templates keep it only in the
commented fallback example. These assertions keep the P1 audit finding (#287)
from coming back.
"""

import json
import os
import re
import shutil
import subprocess
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
DEPLOY = ROOT / "deploy"

HOST_UPSTREAM = re.compile(r"(?m)^\s*reverse_proxy\s+\{\$PROOFMESH_HOST_UPSTREAM:([^}]+)\}")
RAW_UPSTREAM = re.compile(r"(?m)^\s*reverse_proxy\s+(?!\{)(\S+)")


def read(path):
    return path.read_text(encoding="utf-8")


def host_bind():
    for line in read(DEPLOY / "pm-host.env.example").splitlines():
        stripped = line.strip()
        if stripped.startswith("PROOFMESH_RUST_BIND="):
            return stripped.split("=", 1)[1].strip()
    raise AssertionError("pm-host.env.example must set PROOFMESH_RUST_BIND")


def test_caddy_host_upstreams_use_the_single_host_variable():
    caddy = read(DEPLOY / "Caddyfile.example")
    upstreams = HOST_UPSTREAM.findall(caddy)
    assert len(upstreams) >= 3, caddy
    assert set(upstreams) == {host_bind()}, (upstreams, host_bind())


def test_caddy_has_no_hardcoded_upstream_address():
    caddy = read(DEPLOY / "Caddyfile.example")
    match = RAW_UPSTREAM.search(caddy)
    assert match is None, match.group(0) if match else ""


def test_caddy_keeps_the_web_upstream_separate():
    caddy = read(DEPLOY / "Caddyfile.example")
    assert "{$PROOFMESH_WEB_UPSTREAM:127.0.0.1:3000}" in caddy


def test_service_unit_loads_the_env_file_and_does_not_override_the_listener():
    unit = read(DEPLOY / "pm-host.service.example")
    assert "EnvironmentFile=/etc/proofmesh/pm-host.env" in unit
    # The listener is pinned in the env template; the unit must not shadow it.
    assert "Environment=PROOFMESH_RUST_BIND" not in unit


def test_env_template_routes_cover_the_paths_caddy_forwards():
    routes = {
        token.strip()
        for line in read(DEPLOY / "pm-host.env.example").splitlines()
        if line.strip().startswith("PROOFMESH_RUST_ROUTES=")
        for token in line.strip().split("=", 1)[1].split(",")
    }
    # /mcp is only mounted when its route group is enabled; Caddy always
    # forwards it, so a template that drops it turns every MCP call into a 404.
    assert {"health", "runtime", "live", "tiers", "notices", "tasks", "mcp"} <= routes


def test_docs_do_not_reference_the_retired_listener():
    for path in [ROOT / "README.md", *(ROOT / "docs").glob("*.md")]:
        assert "8765" not in read(path), path


def test_fallback_upstream_stays_opt_in():
    active = [
        line
        for line in read(DEPLOY / "pm-host.env.example").splitlines()
        if line.strip().startswith("PROOFMESH_FALLBACK_UPSTREAM=")
    ]
    assert active == [], active


def test_env_template_names_the_paths_and_tools_that_still_need_an_upstream():
    env = read(DEPLOY / "pm-host.env.example")
    for token in (
        "route_not_taken_over",
        "/api/leaderboard",
        "/api/tasks/<id>/merged",
        "get_decomposition_guide",
        "create_task",
        "submit_skeleton",
        "submit_refinement",
    ):
        assert token in env, token


def test_local_run_port_differs_from_the_deployed_listener():
    root_readme = read(ROOT / "README.md")
    assert "127.0.0.1:8787" in root_readme  # bare `cargo run -p pm-host`
    assert host_bind().rsplit(":", 1)[-1] in root_readme  # deployment value
    assert "deploy/pm-host.env.example" in root_readme


def caddy_binary():
    return os.environ.get("CADDY_BIN") or shutil.which("caddy")


def adapt(extra_env=None):
    caddy = caddy_binary()
    if caddy is None:
        pytest.skip("caddy binary not installed (set CADDY_BIN to enable this check)")
    env = {key: value for key, value in os.environ.items() if not key.startswith("PROOFMESH_")}
    env["PROOFMESH_DOMAIN"] = "example.test"
    env.update(extra_env or {})
    proc = subprocess.run(
        [caddy, "adapt", "--config", str(DEPLOY / "Caddyfile.example")],
        cwd=ROOT,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    return json.loads(proc.stdout)


def reverse_proxy_dials(node, found=None):
    found = [] if found is None else found
    if isinstance(node, dict):
        if node.get("handler") == "reverse_proxy":
            found.extend(upstream.get("dial") for upstream in node.get("upstreams", []))
        for value in node.values():
            reverse_proxy_dials(value, found)
    elif isinstance(node, list):
        for item in node:
            reverse_proxy_dials(item, found)
    return found


def test_caddyfile_adapts_with_the_real_binary_when_available():
    dials = reverse_proxy_dials(adapt())
    bind = host_bind()
    assert dials.count(bind) == 3, dials
    assert dials.count("127.0.0.1:3000") == 2, dials


def test_caddyfile_follows_an_upstream_override_when_available():
    dials = reverse_proxy_dials(adapt({"PROOFMESH_HOST_UPSTREAM": "127.0.0.1:9999"}))
    assert dials.count("127.0.0.1:9999") == 3, dials
    assert host_bind() not in dials, dials
