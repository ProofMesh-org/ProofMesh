"""Local-only migration coordinator tests, with no installed services or credentials."""
from contextlib import ExitStack
import hashlib
import io
import json
from pathlib import Path
import sys
import time

import pytest

if sys.platform == "win32":
    pytest.skip("Linux production helper", allow_module_level=True)

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "deploy/production"))
import receive
import window
sys.path.pop(0)

OLD, NEW = "a" * 40, "b" * 40
BIN, MANIFEST = b"test candidate", b"approved manifest"


def sha(data):
    return hashlib.sha256(data).hexdigest()


@pytest.fixture
def site(tmp_path, monkeypatch):
    for module in (window, receive):
        monkeypatch.setattr(module, "BASE", tmp_path)
    for attr, name in [("DRAIN", "production-drain"), ("PENDING", ".migration-pending"), ("AUTH", "plan")]:
        monkeypatch.setattr(window, attr, tmp_path / name)
    plan = dict(previous=OLD, target=NEW, host_sha256=sha(BIN), manifest_sha256=sha(MANIFEST),
                expires_at=int(time.time())+900, not_before=int(time.time())-30, restore_service="isolated")
    window.AUTH.write_text(json.dumps(plan))
    for commit in (OLD, NEW):
        release = tmp_path / "releases" / commit
        (release / "bin").mkdir(parents=True)
        (release / "web").mkdir()
        (release / "release.json").write_text(json.dumps({"engine": commit}))
        (release / "bin/pm-host").write_bytes(BIN if commit == NEW else b"old binary")
        (release / "manifest.json").write_bytes(MANIFEST)

    def point(commit):
        for name in ["host", "assets", "web"]:
            dest = tmp_path / "releases" / commit
            receive.switch(tmp_path / name, dest / "web" if name == "web" else dest)

    point(OLD)
    calls = []

    def check_runtime(commit, active):
        assert active == window.DRAIN.exists()
        assert (tmp_path / "host").resolve().name == commit
        calls.append(f"runtime-{active}")

    monkeypatch.setattr(window, "trusted", lambda path, **kw: path)
    monkeypatch.setattr(window, "runtime", check_runtime)
    monkeypatch.setattr(window, "backup", lambda p, old, check=False: calls.append("preflight" if check else "restore"))
    monkeypatch.setattr(window, "db_check", lambda path, action, **kw: calls.append(action))
    monkeypatch.setattr(window, "run", lambda args, **kw: calls.append(args[1]) or b"inactive")
    monkeypatch.setattr(window, "sample", lambda: calls.append("sample") or "QUIET_SAMPLE_ONLY")
    monkeypatch.setattr(window.time, "sleep", lambda _: None)
    return plan, calls, point


def test_approved_window_order_and_consumption(site):
    plan, calls, point = site
    assert window.permit(OLD, NEW) == plan
    window.prepare(plan, io.BytesIO(BIN))
    assert calls.index("preflight") < calls.index("close") < calls.index("stop") < calls.index("restore")
    assert calls.index("restore") < calls.index("--migrate") < len(calls)-1
    assert calls.count("sample") == 6
    assert receive.pending_window("host", OLD, NEW)["phase"] == "ready"
    with pytest.raises(RuntimeError):
        window.can_start()
    with pytest.raises(RuntimeError):
        window.finish(plan)
    assert window.DRAIN.exists()
    point(NEW)
    window.can_start()
    receive.verify_window_artifacts(receive.pending_window("assets", NEW, NEW), window.BASE/"host")
    window.finish(plan)
    assert calls[-1] == "open"
    assert not window.PENDING.exists() and not window.DRAIN.exists()
    assert (window.BASE/(".migration-completed-" + NEW)).exists()


@pytest.mark.parametrize("bad", ["", "host", f"prepare {OLD} {OLD}", f"finish {OLD} {NEW} extra",
                                 f"prepare {OLD} {NEW}\n", f"prepare {OLD} ../", f"open {OLD} {NEW}"])
def test_reject_commands(bad):
    with pytest.raises(RuntimeError):
        window.parse_command(bad)


def test_reject_wrong_approval_binary_and_expiry(site):
    plan, calls, _ = site
    assert window.parse_command(f"prepare {OLD} {NEW}") == ("prepare", OLD, NEW)
    with pytest.raises(RuntimeError):
        window.permit(NEW, OLD)
    with pytest.raises(RuntimeError):
        window.valid_time(dict(plan, expires_at=0))
    with pytest.raises(RuntimeError):
        window.prepare(plan, io.BytesIO(b"unapproved"))
    assert "stop" not in calls and not window.DRAIN.exists()
    (window.BASE / "host-slot").write_text("blue")
    with pytest.raises(RuntimeError):
        window.permit(OLD, NEW)


@pytest.mark.parametrize("failed", ["preflight", "sample", "close", "restore", "migrate", "open"])
def test_fail_closed(site, monkeypatch, failed):
    plan, calls, point = site
    def block(*args, **kw):
        raise RuntimeError("fixture")
    if failed in ("restore", "preflight"):
        monkeypatch.setattr(window, "backup", lambda p, old, check=False:
                            block() if check == (failed == "preflight") else None)
    if failed == "sample":
        monkeypatch.setattr(window, "sample", block)
    if failed in ("close", "open"):
        monkeypatch.setattr(window, "fence", lambda action, p: block() if action == failed else calls.append(action))
    if failed == "migrate":
        monkeypatch.setattr(window, "db_check", lambda path, action, **kw: block() if action == "--migrate" else None)
    with pytest.raises(RuntimeError, match="fixture"):
        window.prepare(plan, io.BytesIO(BIN))
        point(NEW)
        window.finish(plan)
    assert "open" not in calls
    if failed != "open":
        assert "--migrate" not in calls
    if failed == "preflight":
        assert not window.DRAIN.exists() and not window.PENDING.exists()
    else:
        assert window.DRAIN.exists() and window.PENDING.exists()
        with pytest.raises(RuntimeError):
            receive.pending_window("host", OLD, NEW)
        with pytest.raises(RuntimeError):
            window.can_start()


def test_receiver_rejects_drift_and_never_restarts_old_binary(site, monkeypatch):
    plan, calls, point = site
    window.prepare(plan, io.BytesIO(BIN))
    with pytest.raises(RuntimeError):
        receive.pending_window("host", OLD, "c" * 40)
    state = receive.pending_window("host", OLD, NEW)
    with pytest.raises(RuntimeError):
        receive.verify_window_artifacts(state, window.BASE/"host")
    monkeypatch.setattr(receive.subprocess, "run", lambda args, **kw: calls.append(args[1]))
    with ExitStack() as rollback:
        receive._preserve_link(rollback, window.BASE / "host")
        point(NEW)
    assert calls[-1] == "stop" and "restart" not in calls
    assert (window.BASE / "host").resolve().name == NEW


@pytest.mark.parametrize("data", [b"", b"{}\n{}\n", b'{"decision":"UNKNOWN"}',
                                  b'{"decision":"STOP_INCONSISTENT"}', b'{"decision":"REVIEW_EXPIRED"}'])
def test_sample_refuses_ambiguous_state(site, monkeypatch, data):
    monkeypatch.setattr(window, "run", lambda *args, **kw: data)
    # Restore the real implementation mocked by the fixture.
    with pytest.raises(RuntimeError):
        REAL_SAMPLE()


REAL_SAMPLE = window.sample


def test_publish_only_opens_after_release_receipt():
    script = (ROOT/"deploy/production/publish.sh").read_text()
    assert script.index("window prepare") < script.index("remote host") < script.index("remote assets")
    assert script.index('cmp - "$stage/release.json"') < script.index("window finish")
    assert '[[ "$MIGRATION_SHA" == "$GITHUB_SHA"' in script
    assert '[[ "$WINDOW_KEY" != "$DEPLOY_KEY" ]]' in script


@pytest.mark.parametrize("mode", ["normal", "window", "complete", "drift"])
def test_publish_phases_are_separate(tmp_path, mode):
    import os
    import subprocess

    source = (ROOT/"deploy/production/publish.sh").read_text()
    start = source.index("\nrequire_tip\n", source.index('jq --arg engine "$GITHUB_SHA" --arg version'))
    end = source.index("# The receiver verifies", start)
    stage = tmp_path / "stage"
    (stage / "bin").mkdir(parents=True)
    (stage / "bin/pm-host").write_bytes(BIN)
    (stage / "release.json").write_bytes(MANIFEST)
    commands = """
set -euo pipefail
require_tip() { echo tip; }
window() { echo "window $1"; }
remote() { cat >/dev/null; echo "remote $1"; }
""" + source[start:end] + "echo promote\n"
    env = {"PATH": os.defpath, "stage": str(stage), "GITHUB_SHA": NEW,
           "GITHUB_OUTPUT": str(tmp_path/"outputs"), "previous": OLD}
    if mode != "normal":
        env["MIGRATION_SHA"] = NEW
    if mode in ("complete", "drift"):
        env.update(WINDOW_PREVIOUS=OLD, WINDOW_RECEIPT=sha(MANIFEST if mode == "complete" else BIN))
    proc = subprocess.run(["bash", "-c", commands], env=env, capture_output=True, text=True)
    assert (proc.returncode != 0) == (mode == "drift")
    assert proc.stdout.splitlines() == {
        "normal": ["tip", "remote host", "promote"],
        "window": ["tip", "window prepare", "tip", "remote host"],
        "complete": ["tip", "promote"],
        "drift": ["tip"],
    }[mode]
    if mode == "window":
        assert (tmp_path/"outputs").read_text().splitlines() == [
            f"window_receipt={sha(MANIFEST)}", f"window_previous={OLD}"]


def test_revoked_approval_during_drain_does_not_stop_host(site, monkeypatch):
    plan, calls, _ = site
    monkeypatch.setattr(window, "wait_quiet", lambda *a, **kw: window.AUTH.write_text("{}"))
    with pytest.raises(RuntimeError, match="approval changed"):
        window.prepare(plan, io.BytesIO(BIN))
    assert "stop" not in calls and "--migrate" not in calls
