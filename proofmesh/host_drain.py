"""Local deployment control for a single HTTP host."""

import json
import os
from pathlib import Path
import socket
import sys
import threading
import time

from . import __version__


MAINTENANCE_ERROR = "host_maintenance"
MAINTENANCE_MESSAGE = "Host is under maintenance."


def maintenance_marker(database):
    database = Path(database).resolve()
    return database.with_name(database.name + ".maintenance")


def is_maintenance_enabled(db) -> bool:
    try:
        with db.transaction(write=False) as conn:
            row = conn.execute("SELECT enabled FROM host_maintenance WHERE singleton=1").fetchone()
            return bool(row and row["enabled"])
    except Exception:
        return False


def set_maintenance_state(db, enabled: bool) -> None:
    with db.transaction(write=True) as conn:
        conn.execute(
            """INSERT INTO host_maintenance(singleton, enabled, updated_at)
               VALUES(1, %s, %s)
               ON CONFLICT(singleton) DO UPDATE SET enabled=EXCLUDED.enabled, updated_at=EXCLUDED.updated_at""",
            (1 if enabled else 0, time.time()),
        )


def set_maintenance(args):
    from contextlib import closing
    from .db import ProofMeshDB

    target = getattr(args, "database_url", None) or getattr(args, "db", None)
    schema = getattr(args, "db_schema", None)
    # ``status`` only reports, so it must not bootstrap or migrate the board.
    read_only = getattr(args, "state", None) == "status"
    with closing(ProofMeshDB(target, schema=schema, read_only=read_only, must_exist=read_only)) as db:
        if read_only:
            state = "on" if is_maintenance_enabled(db) else "off"
            print(f"Maintenance {state}")
            return
        set_maintenance_state(db, args.state == "on")
        print(f"Maintenance {args.state}")


def startup_phase(journal, port, mode):
    """A replacement process inherits admission only for the checked installation."""
    try:
        record = json.loads(journal.read_bytes())
    except FileNotFoundError:
        return "serving"
    except (OSError, ValueError, RecursionError):
        return "starting"
    if not isinstance(record, dict):
        return "starting"
    side = record.get("approved_release")
    if side not in ("old", "new"):
        return "starting"
    version_key = "target" if side == "new" else "previous"
    systemd = record.get("systemd")
    if (record.get(side) == str(Path(sys.prefix).resolve()) and record.get(version_key) == __version__
            and record.get("mode") == mode and isinstance(systemd, dict) and systemd.get("port") == port):
        return "serving"
    return "starting"


class HostDrain:
    def __init__(self):
        self.lock = threading.RLock()
        self.phase = "serving"
        self.business = 0
        self.requests = 0

    def enter(self, startup_allowed=False):
        with self.lock:
            if self.phase in ("sealed", "stopping") or (self.phase == "starting" and not startup_allowed):
                return False
            self.requests += 1
            return True

    def start_business(self):
        with self.lock:
            if self.phase != "serving":
                return False
            self.business += 1
            return True

    def leave(self, business):
        with self.lock:
            self.requests -= 1
            self.business -= int(business)

    def poll(self, db):
        with self.lock:
            check_certificates = self.phase == "draining" and not self.business
        if check_certificates:
            # New certificate claims cannot start after draining. Claims already
            # admitted count as business until their transaction has committed.
            with db.transaction(write=False) as conn:
                claimed = conn.execute("SELECT 1 FROM certificate_jobs WHERE status='CLAIMED' "
                                       "AND lease_expires_at>? LIMIT 1", (time.time(),)).fetchone()
            if not claimed:
                with self.lock:
                    self.phase = "sealed"
                with db.verification_changed:
                    db.verification_changed.notify_all()

    def status(self, server):
        with self.lock:
            return dict(phase=self.phase, requests=self.requests, business=self.business,
                        ready=self.phase == "sealed" and not self.requests,
                        pid=os.getpid(), port=server.server_port, journal=server.upgrade_journal,
                        venv=str(Path(sys.prefix).resolve()), version=__version__, mode=server.service.verifier.mode)


class UpgradeControl:
    """One local operator connection owns a drain until the unit stops or it disconnects."""

    def __init__(self, server, path):
        self.server = server
        self.path = Path(path)
        self.listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.stop = threading.Event()
        self.client_lock = threading.Lock()
        self.client = None
        try:
            # systemd supplies a private RuntimeDirectory and cleans it on stop.
            self.listener.bind(str(path))
            self.path.chmod(0o600)
            self.listener.listen(2)
            self.listener.settimeout(0.25)
        except BaseException:
            self.listener.close()
            raise
        self.thread = threading.Thread(target=self.run, daemon=True, name="host-upgrade-control")
        self.thread.start()

    def run(self):
        while not self.stop.is_set():
            try:
                client, _ = self.listener.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            with client:
                with self.client_lock:
                    if self.stop.is_set():
                        return
                    self.client = client
                try:
                    self.session(client)
                except (OSError, ValueError):
                    pass
                finally:
                    with self.client_lock:
                        self.client = None

    def session(self, client):
        drain = self.server.drain
        owns = False
        try:
            with client.makefile("rwb", buffering=0) as stream:
                while not self.stop.is_set():
                    command = stream.readline(32)
                    if not command:
                        break
                    started_draining = False
                    with drain.lock:
                        if command == b"drain\n" and drain.phase == "serving":
                            drain.phase = "draining"
                            owns = True
                            started_draining = True
                        elif command == b"commit-stop\n" and owns and drain.phase == "sealed" and not drain.requests:
                            drain.phase = "stopping"
                            owns = False
                        elif command == b"activate\n" and drain.phase == "starting":
                            drain.phase = "serving"
                        elif command != b"status\n":
                            raise ValueError("unexpected upgrade command")
                    db = self.server.service.db
                    if started_draining:
                        with db.verification_changed:
                            db.verification_changed.notify_all()
                    if owns:
                        drain.poll(db)
                    client.sendall(json.dumps(drain.status(self.server)).encode() + b"\n")
        finally:
            if owns:
                with drain.lock:
                    drain.phase = "serving"

    def close(self):
        self.stop.set()
        self.listener.close()
        with self.client_lock:
            if self.client is not None:
                try:
                    self.client.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
        self.thread.join()
        self.path.unlink(missing_ok=True)
