import os
from types import SimpleNamespace

import pytest

from proofmesh import server


def _args(tmp_path, **overrides):
    values = dict(
        local_worker="auto",
        state_dir=tmp_path,
        verifier_backend="lean",
        verifier_admission_policy="policy.json",
        config=None,
        local_worker_timeout=1.0,
    )
    values.update(overrides)
    return SimpleNamespace(**values)


def test_prepare_local_worker_token_adds_private_credential(tmp_path):
    tokens, credential = server.prepare_local_worker_token(_args(tmp_path), None)
    assert credential is not None
    path = credential["token_file"]
    assert path.read_text().endswith("\n")
    if os.name == "posix":
        assert path.stat().st_mode & 0o777 == 0o600
    assert len(tokens) == 1
    identity = next(iter(tokens.values()))
    assert identity == {"member_id": "local-worker", "role": "draft_verifier"}


def test_merge_local_worker_credential_survives_reload():
    credential = {"token": "local", "identity": {"member_id": "local-worker", "role": "draft_verifier"},
                  "token_file": None}
    assert server.merge_local_worker_credential({"external": {}}, credential)["local"] == credential["identity"]
    assert server.merge_local_worker_credential(None, None) is None


def test_local_worker_url_handles_wildcard_and_ipv6():
    assert server.local_worker_url("", 1234) == "http://127.0.0.1:1234"
    assert server.local_worker_url("0.0.0.0", 1234) == "http://127.0.0.1:1234"
    assert server.local_worker_url("::", 1234) == "http://[::1]:1234"
    assert server.local_worker_url("10.0.0.5", 1234) == "http://10.0.0.5:1234"
    assert server.local_worker_url("::1", 1234) == "http://[::1]:1234"


def test_local_worker_config_uses_admission_auto(tmp_path):
    token = tmp_path / "token"
    token.write_text("t\n")
    token.chmod(0o600)
    config = server.local_worker_config(_args(tmp_path), "http://127.0.0.1:1234", token)
    command = config.command()
    assert "--admission" in command and "auto" in command
    assert "--only-own" not in command


def test_local_worker_config_uses_only_own_without_policy(tmp_path):
    token = tmp_path / "token"
    token.write_text("t\n")
    token.chmod(0o600)
    config = server.local_worker_config(
        _args(tmp_path, verifier_admission_policy=None, verifier_backend="mock"),
        "http://127.0.0.1:1234", token)
    command = config.command()
    assert "--only-own" in command
    assert "--admission" not in command


class _FakeSupervisor:
    instances = []

    def __init__(self, config):
        self.config = config
        self.started = False
        self.stopped = False
        self.ready = True
        _FakeSupervisor.instances.append(self)

    def start(self):
        self.started = True
        return self

    def wait_ready(self, check, timeout):
        self.check = check
        return self.ready

    def stop(self, timeout=10.0):
        self.stopped = True


def test_start_local_worker_registers_then_returns_supervisor(tmp_path, monkeypatch):
    _FakeSupervisor.instances.clear()
    monkeypatch.setattr(server, "LocalWorkerSupervisor", _FakeSupervisor)
    token = tmp_path / "token"
    token.write_text("t\n")
    token.chmod(0o600)
    args = _args(tmp_path)
    # local_worker_config checks the token path; use the real helper but a fake supervisor.
    supervisor = server.start_local_worker(args, object(), "http://127.0.0.1:1234", token)
    assert isinstance(supervisor, _FakeSupervisor)
    assert supervisor.started


def test_start_local_worker_stops_if_not_registered(tmp_path, monkeypatch):
    _FakeSupervisor.instances.clear()
    monkeypatch.setattr(server, "LocalWorkerSupervisor", _FakeSupervisor)
    token = tmp_path / "token"
    token.write_text("t\n")
    token.chmod(0o600)

    supervisor = _FakeSupervisor(server.local_worker_config(_args(tmp_path), "http://127.0.0.1:1234", token))
    supervisor.ready = False
    server.monitor_local_worker(supervisor, object(), 1)
    assert supervisor.stopped


def test_local_worker_attach_is_not_exposed():
    parser = server.host_parser()
    with pytest.raises(SystemExit):
        parser.parse_args(["--local-worker", "attach"])


def test_local_worker_requires_remote_mode(tmp_path):
    parser = server.host_parser()
    args = parser.parse_args(["--local-worker", "auto", "--verifier-mode", "local", "--state-dir", str(tmp_path)])
    with pytest.raises(SystemExit):
        server.build_service(args, object(), parser, {})


def test_local_worker_auto_requires_state_dir():
    parser = server.host_parser()
    args = parser.parse_args(["--local-worker", "auto", "--verifier-mode", "remote", "--verifier-backend", "mock"])
    with pytest.raises(SystemExit):
        server.build_service(args, object(), parser, {})


def test_local_worker_auto_requires_policy_for_lean(tmp_path):
    parser = server.host_parser()
    args = parser.parse_args(["--local-worker", "auto", "--verifier-mode", "remote", "--state-dir", str(tmp_path)])
    with pytest.raises(SystemExit):
        server.build_service(args, object(), parser, {})


def test_local_worker_auto_requires_loopback_host(tmp_path):
    parser = server.host_parser()
    args = parser.parse_args(["--local-worker", "auto", "--verifier-mode", "remote", "--verifier-backend", "mock",
                              "--state-dir", str(tmp_path), "--host", "10.0.0.5"])
    with pytest.raises(SystemExit):
        server.build_service(args, object(), parser, {})
