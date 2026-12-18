import os
import shutil
import subprocess
from pathlib import Path

import pytest


pytestmark = pytest.mark.skipif(os.name == "nt", reason="deployment script requires POSIX shell tools")


SCRIPT = Path(__file__).parents[1] / "deploy" / "proofmesh-host-deploy.sh"


def _write_executable(path: Path, contents: str) -> None:
    path.write_text(contents)
    path.chmod(0o755)


def _run_failed_deploy(tmp_path: Path, prior_target: Path | None) -> tuple[Path, subprocess.CompletedProcess[str]]:
    base_dir = tmp_path / "proofmesh"
    bin_dir = base_dir / "bin"
    worker_dir = base_dir / "worker"
    bin_dir.mkdir(parents=True)
    (worker_dir / "releases").mkdir(parents=True)

    if prior_target is not None:
        prior_target.write_text("old pm-host")
        prior_target.chmod(0o755)
        (bin_dir / "pm-host").symlink_to(prior_target)

    fake_commands = tmp_path / "fake-commands"
    fake_commands.mkdir()
    (fake_commands / "install").write_text("""#!/usr/bin/env bash
set -eu
source="${@: -2:1}"
destination="${@: -1}"
cp "$source" "$destination"
chmod 0755 "$destination" 2>/dev/null || true
""")
    (fake_commands / "install").chmod(0o755)
    _write_executable(fake_commands / "chown", "#!/bin/sh\nexit 0\n")
    _write_executable(fake_commands / "su", "#!/bin/sh\nexit 0\n")
    _write_executable(fake_commands / "runuser", "#!/bin/sh\nshift 3\nexec \"$@\"\n")
    _write_executable(fake_commands / "systemctl", "#!/bin/sh\nexit 1\n")
    _write_executable(fake_commands / "journalctl", "#!/bin/sh\nexit 0\n")
    _write_executable(
        fake_commands / "python",
        "#!/bin/sh\nprintf '%s\\n' 'worker-test-version'\n",
    )

    server_env = tmp_path / "server.env"
    host_env = tmp_path / "host.env"
    server_env.write_text("DATABASE_URL=unused\n")
    host_env.write_text("")
    fake_python = base_dir / "venv" / "bin" / "python"
    fake_python.parent.mkdir(parents=True)
    shutil.copy2(fake_commands / "python", fake_python)
    fake_python.chmod(0o755)

    archive_root = tmp_path / "archive"
    (archive_root / "bin").mkdir(parents=True)
    (archive_root / "worker").mkdir()
    staged_binary = archive_root / "bin" / "pm-host"
    staged_binary.write_text("candidate pm-host")
    staged_binary.chmod(0o755)
    worker = archive_root / "worker" / "worker.pyz"
    worker.write_text("candidate worker")
    (archive_root / "worker" / "worker.pyz.sha256").write_text("placeholder  worker.pyz\n")
    (archive_root / "worker" / "worker-bundle.json").write_text("{}\n")
    subprocess.run(
        ["sha256sum", "worker.pyz"],
        cwd=archive_root / "worker",
        check=True,
        stdout=(archive_root / "worker" / "worker.pyz.sha256").open("w"),
    )
    (archive_root / "bin" / "pm-host.sha256").write_text(
        subprocess.check_output(["sha256sum", "pm-host"], cwd=archive_root / "bin", text=True)
    )
    archive = tmp_path / "release.tar.gz"
    subprocess.run(["tar", "-czf", str(archive), "-C", str(archive_root), "bin", "worker"], check=True)

    deployed_script = tmp_path / "proofmesh-host-deploy.sh"
    script_text = SCRIPT.read_text()
    replacements = {
        'BASE_DIR="/opt/proofmesh"': f'BASE_DIR={base_dir.as_posix()!r}',
        'VENV_PYTHON="${BASE_DIR}/venv/bin/python"': 'VENV_PYTHON="${BASE_DIR}/venv/bin/python"',
        'SERVER_ENV="/etc/proofmesh/server.env"': f'SERVER_ENV={server_env.as_posix()!r}',
        'HOST_ENV="/etc/proofmesh/pm-host.env"': f'HOST_ENV={host_env.as_posix()!r}',
    }
    for old, new in replacements.items():
        script_text = script_text.replace(old, new)
    deployed_script.write_text(script_text)
    deployed_script.chmod(0o755)

    result = subprocess.run(
        [str(deployed_script), "abcdef123456"],
        input=archive.read_bytes(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "PATH": f"{fake_commands}{os.pathsep}{os.environ['PATH']}"},
        check=False,
    )
    return bin_dir / "pm-host", result


def test_failed_first_install_removes_candidate_symlink(tmp_path):
    live_link, result = _run_failed_deploy(tmp_path, prior_target=None)

    assert result.returncode != 0
    assert not live_link.exists()
    assert not live_link.is_symlink()


def test_failed_upgrade_restores_previous_binary_symlink(tmp_path):
    old_binary = tmp_path / "proofmesh" / "bin" / "pm-host-old"
    live_link, result = _run_failed_deploy(tmp_path, prior_target=old_binary)

    assert result.returncode != 0
    assert live_link.is_symlink()
    assert live_link.resolve() == old_binary
