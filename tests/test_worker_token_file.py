import os
from pathlib import Path

import pytest

from proofmesh.worker import read_token_file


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
