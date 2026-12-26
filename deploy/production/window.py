#!/usr/bin/python3 -I
"""Separately installed, root-owned forced command for an approved migration only."""
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import time

BASE = Path("/opt/proofmesh/production")
LIB = Path("/usr/local/libexec/proofmesh-window")
AUTH = Path("/etc/proofmesh/production-window.json")
DB_ENV = Path("/etc/proofmesh/v3-db.env")
PENDING = BASE / ".migration-pending"
DRAIN = BASE / "production-drain"
HOST = "pm-host.service"
ENV = {"HOME": "/root", "PATH": "/usr/bin:/bin", "LC_ALL": "C"}
SHA = r"[0-9a-f]{40}"
DIGEST = r"[0-9a-f]{64}"
MAX_HOST = 96 * 1024 * 1024


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def trusted(path, *, private=False):
    require(path.is_absolute() and path.resolve(strict=True) == path, "unsafe installation path")
    for parent in path.parents:
        info = parent.stat()
        require(info.st_uid == 0 and not info.st_mode & 0o022, "writable parent")
    info = path.lstat()
    require(stat.S_ISREG(info.st_mode) and info.st_uid == 0
            and not info.st_mode & (0o077 if private else 0o022), "unsafe file")
    return path


def digest(path):
    with trusted(path).open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def parse_command(command):
    m = re.fullmatch(f"(prepare|finish) ({SHA}) ({SHA})", command)
    require(m and m[2] != m[3], "unexpected migration command")
    return m.groups()


def valid_time(plan):
    start, end = plan["not_before"], plan["expires_at"]
    require(type(start) is int and type(end) is int and start <= time.time() < end
            and end - start <= 14400, "outside the local migration window")


def still_authorized(plan):
    valid_time(plan)
    require(json.loads(trusted(AUTH, private=True).read_text()) == plan, "local approval changed")


def permit(previous, target):
    plan = json.loads(trusted(AUTH, private=True).read_text())
    require((plan["previous"], plan["target"]) == (previous, target), "release not authorized")
    valid_time(plan)
    for name in ("host_sha256", "manifest_sha256"):
        require(re.fullmatch(DIGEST, plan[name]), "invalid approved digest")
    require(re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", plan["restore_service"])
            and plan["restore_service"] != "proofmesh-production", "invalid restore service")
    require(not os.path.lexists(BASE / "host-slot"), "migration requires single-slot isolation")
    return plan


def record(path, data, *, exclusive=False):
    fd, name = tempfile.mkstemp(dir=BASE)
    try:
        with os.fdopen(fd, "w") as f:
            json.dump(data, f, sort_keys=True)
            f.flush()
            os.fsync(f.fileno())
        if exclusive:
            os.link(name, path)
        else:
            os.replace(name, path)
        sync_base()
    finally:
        Path(name).unlink(missing_ok=True)


def sync_base():
    fd = os.open(BASE, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def run(args, *, env=ENV, timeout=60, expected=0):
    # Never forward arbitrary program output, PostgreSQL messages or DSNs to CI.
    proc = subprocess.run(args, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, env=env)
    require(proc.returncode == expected, f"{Path(args[0]).name} unexpected exit {proc.returncode}")
    return proc.stdout


def fence(action, plan):
    # Site-specific write fence also validates the Host and backup database identity.
    run([trusted(LIB / "write-fence"), action, plan["previous"], plan["target"]], timeout=180)


def db_check(host, action, *, expected=0):
    run(["systemd-run", "--quiet", "--wait", "--pipe", "--collect", "--uid=proofmesh",
         "--gid=proofmesh", "-p", f"EnvironmentFile={trusted(DB_ENV)}",
         "-p", "RuntimeMaxSec=600", "-p", "NoNewPrivileges=true",
         "-p", "ProtectSystem=strict", "--", trusted(host), action], timeout=630, expected=expected)


def backup(plan, old, *, check=False):
    env = dict(ENV, PM_WINDOW_ID=plan["target"], PM_OLD_HOST=str(old),
               PM_BACKUP_ROOT=plan["backup_root"], PM_OFFSITE_ROOT=plan["offsite_root"],
               PM_RESTORE_SERVICE=plan["restore_service"])
    cmd = ["/bin/bash", "-p", trusted(LIB / "verify-window-backup.sh")]
    run(cmd + (["--check"] if check else []), env=env, timeout=120 if check else 1200)
    if not check:
        trusted(Path(plan["backup_root"]) / plan["target"] / "VERIFIED")


def runtime(sha, active):
    conn = http.client.HTTPConnection("127.0.0.1", 8788, timeout=6)
    try:
        conn.request("GET", "/api/runtime")
        response = conn.getresponse()
        require(response.status == 200, "runtime unavailable")
        data = json.loads(response.read(131072))
        require(data.get("commit") == sha and data.get("production_drain_enabled") is True
                and data.get("production_drain_active") is active, "Host drain acknowledgement failed")
    finally:
        conn.close()


def sample():
    raw = run(["psql", "-XqAt", "-v", "ON_ERROR_STOP=1", "-d", "service=proofmesh-production",
               "-f", trusted(LIB / "drain-readonly.sql")], timeout=18)
    require(len(raw.splitlines()) == 1, "expected one drain sample")
    decision = json.loads(raw)["decision"]
    require(decision in {"QUIET_SAMPLE_ONLY", "STOP_IN_FLIGHT", "REVIEW_SESSIONS"},
            "inconsistent or ambiguous drain sample")
    return decision


def wait_quiet(plan, *, stopped):
    deadline = time.monotonic() + (60 if stopped else 1800)
    quiet = 0
    while time.monotonic() < deadline:
        valid_time(plan)
        if stopped:
            require(run(["systemctl", "show", HOST, "--value", "-p", "ActiveState"]).strip()
                    == b"inactive", "old Host must stay stopped")
        else:
            runtime(plan["previous"], True)
        result = sample()
        quiet = quiet + 1 if result == "QUIET_SAMPLE_ONLY" else 0
        if quiet >= 2:
            return
        if stopped:
            require(result != "STOP_IN_FLIGHT", "work reappeared after fencing")
        time.sleep(5)
    raise RuntimeError("drain timeout")


def installed(sha, *, assets=False):
    release = BASE / "releases" / sha
    require((BASE / "host").resolve(strict=True) == release
            and json.loads(trusted(release / "release.json").read_text())["engine"] == sha,
            "unexpected installed release")
    if assets:
        require((BASE / "assets").resolve(strict=True) == release
                and (BASE / "web").resolve(strict=True) == release / "web", "assets incomplete")
    return trusted(release / "bin/pm-host")


def candidate(stream, path, expected):
    data = stream.read(MAX_HOST + 1)
    require(0 < len(data) <= MAX_HOST and hashlib.sha256(data).hexdigest() == expected,
            "unapproved candidate binary")
    with path.open("xb") as f:
        f.write(data)
        os.fchmod(f.fileno(), 0o755)
    require(digest(path) == expected, "staged binary changed")


def can_start():
    # Called as a local systemd ExecCondition, including after an unclean boot.
    if not os.path.lexists(PENDING):
        return
    state = json.loads(trusted(PENDING, private=True).read_text())
    require(state["phase"] == "ready" and re.fullmatch(SHA, state["target"])
            and json.loads(trusted(DRAIN, private=True).read_text()) == {"target": state["target"]}
            and digest(installed(state["target"])) == state["host_sha256"],
            "incomplete database window blocks Host restart")


def prepare(plan, stream):
    before, after = plan["previous"], plan["target"]
    require(not os.path.lexists(PENDING) and not os.path.lexists(DRAIN), "window already active")
    old = installed(before, assets=True)
    runtime(before, False)
    fence("check", plan)
    backup(plan, old, check=True)
    db_check(old, "--check-migrations")
    with tempfile.TemporaryDirectory(dir=BASE, prefix=".window-") as temp:
        path = Path(temp) / "pm-host"
        candidate(stream, path, plan["host_sha256"])
        path.parent.chmod(0o711)
        db_check(path, "--check-migrations", expected=2)
        still_authorized(plan)
        state = {key: plan[key] for key in ("previous", "target", "host_sha256", "manifest_sha256", "expires_at")}
        state["authorization"] = digest(AUTH)
        record(PENDING, dict(state, phase="draining"), exclusive=True)
        record(DRAIN, {"target": after}, exclusive=True)
        print("Dispatch paused. Waiting for two quiet samples.", flush=True)
        wait_quiet(plan, stopped=False)
        still_authorized(plan)
        fence("close", plan)
        fence("verify", plan)
        run(["systemctl", "stop", HOST], timeout=150)
        wait_quiet(plan, stopped=True)
        record(PENDING, dict(state, phase="backup"))
        print("Host stopped. Verifying the offsite restore.", flush=True)
        backup(plan, old)
        fence("verify", plan)
        wait_quiet(plan, stopped=True)
        require(installed(before, assets=True) == old and digest(AUTH) == state["authorization"]
                and digest(path) == plan["host_sha256"], "window changed during backup")
        db_check(old, "--check-migrations")
        still_authorized(plan)
        record(PENDING, dict(state, phase="migrating"))
        print("Verified backup. Applying approved migrations.", flush=True)
        db_check(path, "--migrate")
        db_check(path, "--check-migrations")
        fence("verify", plan)
        valid_time(plan)
        record(PENDING, dict(state, phase="ready"))
        print("Ledger verified. Awaiting the matching production receiver.", flush=True)


def finish(plan):
    state = json.loads(trusted(PENDING, private=True).read_text())
    after = plan["target"]
    require(state["phase"] == "ready" and state["authorization"] == digest(AUTH)
            and all(state[k] == plan[k] for k in ("previous", "target", "host_sha256", "manifest_sha256"))
            and json.loads(trusted(DRAIN, private=True).read_text()) == {"target": after},
            "wrong or incomplete window")
    new = installed(after, assets=True)
    require(digest(new) == plan["host_sha256"]
            and digest(BASE / "releases" / after / "manifest.json") == plan["manifest_sha256"],
            "unexpected deployed candidate")
    runtime(after, True)
    db_check(new, "--check-migrations")
    fence("verify", plan)
    still_authorized(plan)
    # This is the last step, after the release receipt and both public links passed.
    # Keep the durable marker on every failure for explicit recovery.
    record(PENDING, dict(state, phase="reopening"))
    DRAIN.unlink()
    try:
        runtime(after, False)
        fence("open", plan)
        PENDING.rename(BASE / (".migration-completed-" + after))
        sync_base()
    except BaseException:
        try:
            record(DRAIN, {"target": after}, exclusive=True)
            if not os.path.lexists(PENDING):
                record(PENDING, dict(state, phase="reopening"), exclusive=True)
        finally:
            fence("close", plan)
            fence("verify", plan)
        raise
    print("Production release verified. Dispatch resumed.", flush=True)


def main():
    if (os.geteuid() == 0 and sys.argv[1:] == ["--can-start"]
            and "SSH_ORIGINAL_COMMAND" not in os.environ):
        can_start()
        return
    require(os.geteuid() == 0 and len(sys.argv) == 1, "forced command only")
    action, before, after = parse_command(os.environ.get("SSH_ORIGINAL_COMMAND", ""))
    os.umask(0o077)
    with (BASE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        plan = permit(before, after)
        if action == "prepare":
            require(not os.path.lexists(BASE / (".migration-completed-" + after)), "window consumed")
            prepare(plan, sys.stdin.buffer)
        else:
            finish(plan)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        reason = str(exc) if type(exc) is RuntimeError else type(exc).__name__
        print(f"Migration stopped ({reason}). Inspect protected local state before recovery.", file=sys.stderr)
        sys.exit(1)
