"""Lifecycle for an optional same-machine Verifier Worker.

The Host owns the process; the Worker still talks to the normal
`/api/verifiers/*` endpoints, so local and remote workers share one protocol.
"""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import re
import signal
import stat as stat_module
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit

WORKER_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}")
MAX_TOKEN_BYTES = 4096
_RESERVED_ARGS = {"--url", "--token", "--token-file", "--worker-id", "--backend"}


@dataclass(frozen=True)
class LocalWorkerConfig:
    url: str
    token_file: Path
    worker_id: str
    backend: str = "lean"
    args: tuple[str, ...] = ()
    python: str = sys.executable
    log_path: Path | None = None

    def validate(self) -> None:
        parts = urlsplit(self.url)
        if (parts.scheme not in ("http", "https") or not parts.hostname
                or parts.username is not None or parts.password is not None):
            raise ValueError("local worker URL must be an absolute http(s) URL without credentials")
        if parts.scheme == "http" and parts.hostname not in ("localhost", "127.0.0.1", "::1"):
            raise ValueError("plain http local worker URL must be loopback; use https for non-loopback hosts")
        if not WORKER_ID_RE.fullmatch(self.worker_id):
            raise ValueError("invalid local worker id")
        if self.backend not in ("lean", "mock"):
            raise ValueError("local worker backend must be lean or mock")
        if any(not isinstance(arg, str) for arg in self.args):
            raise ValueError("local worker args must be strings")
        for arg in self.args:
            if arg.partition("=")[0] in _RESERVED_ARGS:
                raise ValueError(f"local worker args cannot override {arg.partition('=')[0]}")
        path = Path(self.token_file).expanduser()
        try:
            info = path.stat()
        except OSError as exc:
            raise ValueError(f"cannot read local worker token: {exc}") from exc
        if not stat_module.S_ISREG(info.st_mode):
            raise ValueError("local worker token must be a regular file")
        if os.name != "nt":
            if info.st_mode & 0o077:
                raise ValueError("local worker token must not be group/world accessible; run chmod 600")
            if info.st_uid != os.getuid():
                raise ValueError("local worker token must be owned by the current user")

    def command(self) -> list[str]:
        self.validate()
        return [
            self.python, "-m", "proofmesh.worker",
            "--url", self.url,
            "--token-file", str(Path(self.token_file).expanduser()),
            "--worker-id", self.worker_id,
            "--backend", self.backend,
            *self.args,
        ]


def create_token_file(path: Path, token: str) -> Path:
    """Atomically replace a 0600 Worker token file."""
    if not isinstance(token, str) or not token.strip():
        raise ValueError("local worker token must not be empty")
    token = token.strip()
    if "\n" in token or "\r" in token:
        raise ValueError("local worker token must be a single line")
    if len(token.encode("utf-8")) > MAX_TOKEN_BYTES:
        raise ValueError(f"local worker token is too large (max {MAX_TOKEN_BYTES} bytes)")
    path = Path(path).expanduser()
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=".proofmesh-worker-")
    try:
        if hasattr(os, "fchmod"):
            os.fchmod(fd, 0o600)
        stream = os.fdopen(fd, "wb")
        fd = None
        with stream:
            stream.write((token + "\n").encode("utf-8"))
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if fd is not None:
            os.close(fd)
        try:
            os.unlink(temporary)
        except FileNotFoundError:
            pass
    return path


class LocalWorkerSupervisor:
    """Start/stop one Worker subprocess; never imports the compiler."""

    def __init__(self, config: LocalWorkerConfig, *, command: list[str] | None = None):
        self.config = config
        self._command = command
        self._process: subprocess.Popen | None = None
        self._log = None
        self._lock = threading.RLock()
        self._stop_event = threading.Event()

    @property
    def running(self) -> bool:
        with self._lock:
            return self._process is not None and self._process.poll() is None

    @property
    def pid(self) -> int | None:
        with self._lock:
            return self._process.pid if self._process is not None else None

    def start(self) -> LocalWorkerSupervisor:
        with self._lock:
            if self._process is not None and self._process.poll() is None:
                return self
            self._stop_event.clear()
            command = self._command if self._command is not None else self.config.command()
            if self._log is None and self.config.log_path is not None:
                path = self.config.log_path.expanduser()
                path.parent.mkdir(parents=True, exist_ok=True)
                self._log = path.open("ab")
            kwargs = {}
            if os.name == "posix":
                kwargs["start_new_session"] = True
            elif os.name == "nt":
                kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
            try:
                self._process = subprocess.Popen(
                    command,
                    stdin=subprocess.DEVNULL,
                    stdout=self._log or subprocess.DEVNULL,
                    stderr=subprocess.STDOUT if self._log else subprocess.DEVNULL,
                    **kwargs,
                )
            except BaseException:
                self._close_log_locked()
                raise
            return self

    def wait_ready(self, check, *, timeout: float = 15.0, interval: float = 0.2) -> bool:
        """Poll a Host-provided check until the Worker is registered or exits."""
        if interval <= 0:
            raise ValueError("interval must be positive")
        if timeout < 0:
            raise ValueError("timeout must be nonnegative")
        deadline = time.monotonic() + timeout
        while True:
            if check():
                return True
            if self._stop_event.is_set() or not self.running:
                return False
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return bool(check())
            self._stop_event.wait(min(interval, remaining))

    def stop(self, *, timeout: float = 10.0) -> int | None:
        with self._lock:
            process, log = self._process, self._log
            self._process = None
            self._log = None
            self._stop_event.set()
        if process is None:
            if log is not None:
                log.close()
            return None
        try:
            if process.poll() is None:
                if os.name == "posix":
                    self._signal(process, signal.SIGTERM)
                else:
                    process.terminate()
                try:
                    process.wait(timeout=timeout)
                except subprocess.TimeoutExpired:
                    if os.name == "posix":
                        self._signal(process, signal.SIGKILL)
                    else:
                        process.kill()
                    process.wait(timeout=5)
            return process.returncode
        finally:
            if log is not None:
                log.close()

    @staticmethod
    def _signal(process, signum):
        try:
            os.killpg(process.pid, signum)
        except (ProcessLookupError, PermissionError):
            try:
                process.send_signal(signum)
            except (ProcessLookupError, OSError):
                pass

    def _close_log_locked(self) -> None:
        if self._log is not None:
            self._log.close()
            self._log = None

    def __enter__(self) -> LocalWorkerSupervisor:
        return self.start()

    def __exit__(self, *exc) -> None:
        self.stop()
