"""Lifecycle for an optional same-machine Verifier Worker.

The Host owns the process; the Worker still talks to the normal
`/api/verifiers/*` endpoints, so local and remote workers share one protocol.
"""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import urlsplit

WORKER_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}")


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
        if parts.scheme not in ("http", "https") or not parts.netloc:
            raise ValueError("local worker URL must be an absolute http(s) URL")
        if not WORKER_ID.fullmatch(self.worker_id):
            raise ValueError("invalid local worker id")
        if self.backend not in ("lean", "mock"):
            raise ValueError("local worker backend must be lean or mock")
        if any(not isinstance(arg, str) for arg in self.args):
            raise ValueError("local worker args must be strings")
        path = self.token_file.expanduser()
        try:
            stat = path.stat()
        except OSError as exc:
            raise ValueError(f"cannot read local worker token: {exc}") from exc
        if not path.is_file():
            raise ValueError("local worker token must be a regular file")
        if os.name != "nt":
            if stat.st_mode & 0o077:
                raise ValueError("local worker token must not be group/world accessible; run chmod 600")
            if stat.st_uid != os.getuid():
                raise ValueError("local worker token must be owned by the current user")

    def command(self) -> list[str]:
        self.validate()
        return [
            self.python, "-m", "proofmesh.worker",
            "--url", self.url,
            "--token-file", str(self.token_file.expanduser()),
            "--worker-id", self.worker_id,
            "--backend", self.backend,
            *self.args,
        ]


def create_token_file(path: Path, token: str) -> Path:
    """Write a private Worker token atomically enough for the supervisor."""
    if not isinstance(token, str) or not token.strip():
        raise ValueError("local worker token must not be empty")
    path = Path(path).expanduser()
    path.parent.mkdir(parents=True, exist_ok=True)
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    fd = os.open(path, flags, 0o600)
    try:
        os.write(fd, (token.strip() + "\n").encode("utf-8"))
        if hasattr(os, "fchmod"):
            os.fchmod(fd, 0o600)
    finally:
        os.close(fd)
    return path


class LocalWorkerSupervisor:
    """Start/stop one Worker subprocess; never imports the compiler."""

    def __init__(self, config: LocalWorkerConfig, *, command: list[str] | None = None):
        self.config = config
        self._command = command
        self._process: subprocess.Popen | None = None
        self._log = None

    @property
    def running(self) -> bool:
        return self._process is not None and self._process.poll() is None

    @property
    def pid(self) -> int | None:
        return self._process.pid if self._process is not None else None

    def start(self) -> "LocalWorkerSupervisor":
        if self.running:
            return self
        command = self._command if self._command is not None else self.config.command()
        if not self._log and self.config.log_path is not None:
            path = self.config.log_path.expanduser()
            path.parent.mkdir(parents=True, exist_ok=True)
            self._log = path.open("ab")
        try:
            self._process = subprocess.Popen(
                command,
                stdin=subprocess.DEVNULL,
                stdout=self._log or subprocess.DEVNULL,
                stderr=subprocess.STDOUT if self._log else subprocess.DEVNULL,
                start_new_session=True,
            )
        except BaseException:
            self._close_log()
            raise
        return self

    def wait_ready(self, check, *, timeout: float = 15.0, interval: float = 0.2) -> bool:
        """Poll a Host-provided check until the Worker is registered or exits."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if check():
                return True
            if not self.running:
                return False
            time.sleep(interval)
        return False

    def stop(self, *, timeout: float = 10.0) -> int | None:
        process = self._process
        if process is None:
            return None
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        code = process.returncode
        self._process = None
        self._close_log()
        return code

    def _close_log(self):
        if self._log is not None:
            self._log.close()
            self._log = None

    def __enter__(self) -> "LocalWorkerSupervisor":
        return self.start()

    def __exit__(self, *exc):
        self.stop()
