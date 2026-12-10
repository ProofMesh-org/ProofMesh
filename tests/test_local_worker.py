import os
import subprocess
import sys

import pytest

from proofmesh.local_worker import LocalWorkerConfig, LocalWorkerSupervisor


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
        args=("--admission", "shared"),
    )
    command = config.command()
    assert command[:3] == [sys.executable, "-m", "proofmesh.worker"]
    assert "--token-file" in command and "--worker-id" in command
    assert command[-2:] == ["--admission", "shared"]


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
