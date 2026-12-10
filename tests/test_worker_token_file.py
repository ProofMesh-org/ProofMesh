import os
from pathlib import Path

import pytest

import proofmesh.worker as worker_module
from proofmesh.worker import read_token_file, request_host_json


def test_worker_token_file_requires_private_mode(tmp_path):
    path = tmp_path / "token"
    path.write_text("secret\n")
    if os.name == "posix":
        path.chmod(0o644)
        with pytest.raises(ValueError, match="chmod 600"):
            read_token_file(path)
    path.chmod(0o600)
    assert read_token_file(path) == "secret"


def test_worker_token_file_rejects_empty(tmp_path):
    path = tmp_path / "token"
    path.write_text("\n")
    path.chmod(0o600)
    with pytest.raises(ValueError, match="empty"):
        read_token_file(path)


def test_worker_token_file_rejects_oversize(tmp_path):
    path = tmp_path / "token"
    path.write_bytes(b"x" * (worker_module.MAX_TOKEN_BYTES + 1))
    path.chmod(0o600)
    with pytest.raises(ValueError, match="too large"):
        read_token_file(path)


def test_token_and_token_file_are_mutually_exclusive():
    with pytest.raises(SystemExit) as exc:
        worker_module.main(["--token", "secret", "--token-file", "/tmp/token"])
    assert exc.value.code == 2


def test_request_host_json_rejects_non_http_url():
    with pytest.raises(ValueError, match="http"):
        request_host_json("ftp://example.invalid", "secret", "/api/verifiers/admission")
