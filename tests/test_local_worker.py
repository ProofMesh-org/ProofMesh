import os
import subprocess
import sys

import pytest

from proofmesh.local_worker import LocalWorkerConfig, LocalWorkerSupervisor, create_token_file


def _token(tmp_path):
    path = tmp_path / "worker.token"
    path.write_text("secret\n")
    path.chmod(0o600)
    return path


def test_config_builds_worker_command(tmp_path):
    config = LocalWorkerConfig(
        url="http://127.0.0.1:1234",
        token_file=_token(tmp_path),
        worker_id="local-box",
        args=("--tier", "basic"),
    )
    command = config.command()
    assert command[:3] == [sys.executable, "-m", "proofmesh.worker"]
    assert "--token-file" in command and "--worker-id" in command
    assert command[-2:] == ["--tier", "basic"]


def test_config_rejects_public_token(tmp_path):
    token = _token(tmp_path)
    if os.name == "posix":
        token.chmod(0o644)
        with pytest.raises(ValueError, match="chmod 600"):
            LocalWorkerConfig(url="http://127.0.0.1:1", token_file=token, worker_id="w").validate()


def test_config_rejects_invalid_url(tmp_path):
    with pytest.raises(ValueError, match="http"):
        LocalWorkerConfig(url="ftp://example.invalid", token_file=_token(tmp_path), worker_id="w").validate()


def test_supervisor_starts_and_stops(tmp_path):
    config = LocalWorkerConfig(
        url="http://127.0.0.1:1",
        token_file=_token(tmp_path),
        worker_id="w",
        log_path=tmp_path / "worker.log",
    )
    command = [sys.executable, "-c", "import time; time.sleep(30)"]
    supervisor = LocalWorkerSupervisor(config, command=command).start()
    try:
        assert supervisor.running
        assert supervisor.pid
        assert (tmp_path / "worker.log").exists()
    finally:
        code = supervisor.stop(timeout=1)
    assert code is not None
    assert not supervisor.running


def test_supervisor_context_manager(tmp_path):
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    with LocalWorkerSupervisor(config, command=[sys.executable, "-c", "import time; time.sleep(30)"]) as worker:
        assert worker.running
    assert not worker.running


def test_supervisor_module_does_not_import_compiler():
    code = "import sys, proofmesh.local_worker; " \
           "assert 'proofmesh.verifier' not in sys.modules, sys.modules.keys()"
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_create_token_file_is_private(tmp_path):
    path = create_token_file(tmp_path / "worker.token", "secret")
    assert path.read_text() == "secret\n"
    if os.name == "posix":
        assert path.stat().st_mode & 0o777 == 0o600


def test_wait_ready_checks_registration(tmp_path):
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    calls = []
    supervisor = LocalWorkerSupervisor(config, command=[sys.executable, "-c", "import time; time.sleep(30)"]).start()
    try:
        assert supervisor.wait_ready(lambda: calls.append(1) or len(calls) >= 2, timeout=2, interval=0.01)
    finally:
        supervisor.stop(timeout=1)


def test_wait_ready_false_when_worker_exits(tmp_path):
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    supervisor = LocalWorkerSupervisor(config, command=[sys.executable, "-c", "pass"]).start()
    try:
        assert not supervisor.wait_ready(lambda: False, timeout=1, interval=0.01)
    finally:
        supervisor.stop(timeout=1)


def test_config_rejects_reserved_override(tmp_path):
    with pytest.raises(ValueError, match="cannot override"):
        LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w",
                          args=("--url", "http://evil.invalid")).validate()


def test_config_rejects_credentials_in_url(tmp_path):
    with pytest.raises(ValueError, match="without credentials"):
        LocalWorkerConfig(url="http://user:pass@127.0.0.1:1", token_file=_token(tmp_path), worker_id="w").validate()


def test_create_token_file_replaces_wide_file(tmp_path):
    path = tmp_path / "worker.token"
    path.write_text("old\n")
    path.chmod(0o644)
    created = create_token_file(path, "new")
    assert created.read_text() == "new\n"
    if os.name == "posix":
        assert created.stat().st_mode & 0o777 == 0o600


def test_create_token_file_rejects_multiline_and_oversize(tmp_path):
    with pytest.raises(ValueError, match="single line"):
        create_token_file(tmp_path / "a", "line1\nline2")
    with pytest.raises(ValueError, match="too large"):
        create_token_file(tmp_path / "b", "x" * 4097)


def test_wait_ready_timeout_edges(tmp_path):
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    supervisor = LocalWorkerSupervisor(config, command=[sys.executable, "-c", "import time; time.sleep(30)"]).start()
    try:
        with pytest.raises(ValueError, match="interval"):
            supervisor.wait_ready(lambda: True, timeout=0, interval=0)
        with pytest.raises(ValueError, match="timeout"):
            supervisor.wait_ready(lambda: True, timeout=-1)
        assert not supervisor.wait_ready(lambda: False, timeout=0, interval=0.01)
    finally:
        supervisor.stop(timeout=1)


def test_concurrent_stop_is_safe(tmp_path):
    from concurrent.futures import ThreadPoolExecutor
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    supervisor = LocalWorkerSupervisor(config, command=[sys.executable, "-c", "import time; time.sleep(30)"]).start()
    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(lambda _: supervisor.stop(timeout=1), range(2)))
    assert not supervisor.running


def test_stop_on_non_posix_timeout_uses_terminate_then_kill(tmp_path, monkeypatch):
    config = LocalWorkerConfig(url="http://127.0.0.1:1", token_file=_token(tmp_path), worker_id="w")
    supervisor = LocalWorkerSupervisor(config)

    class FakeProcess:
        pid = 123
        returncode = -9
        calls = []

        def poll(self):
            return None

        def terminate(self):
            self.calls.append("terminate")

        def kill(self):
            self.calls.append("kill")

        def wait(self, timeout=None):
            if "terminate" in self.calls and "kill" not in self.calls:
                raise subprocess.TimeoutExpired("worker", timeout)
            return self.returncode

    process = FakeProcess()
    supervisor._process = process
    monkeypatch.setattr("proofmesh.local_worker.os.name", "nt")
    assert supervisor.stop(timeout=0.01) == -9
    assert process.calls == ["terminate", "kill"]


def test_config_rejects_plain_http_non_loopback(tmp_path):
    with pytest.raises(ValueError, match="loopback"):
        LocalWorkerConfig(url="http://10.0.0.5:1", token_file=_token(tmp_path), worker_id="w").validate()
