"""End-to-end tests for the production Caddy upgrade and rollback tool."""

from __future__ import annotations

import hashlib
import os
import stat
import subprocess
import tarfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "deploy/production/upgrade-caddy.sh"


def make_fake_caddy(path: Path, version: str) -> None:
    path.write_text(
        """#!/bin/sh
set -eu
case "${1:-}" in
  version)
    printf '%s\\n' "__VERSION__"
    ;;
  validate)
    config=''
    while [ "$#" -gt 0 ]; do
      if [ "$1" = "--config" ]; then
        config=$2
        shift 2
      else
        shift
      fi
    done
    grep -q INVALID "$config" && exit 1
    printf 'Valid configuration\\n'
    ;;
  *)
    exit 0
    ;;
esac
""".replace("__VERSION__", version))
    path.chmod(0o754)


def make_archive(tmp_path: Path, version: str = "v2.11.9") -> Path:
    source = tmp_path / f"caddy-{version}"
    make_fake_caddy(source, version)
    archive = tmp_path / f"caddy_2.11.9_linux_amd64_{version}.tar.gz"
    with tarfile.open(archive, "w:gz") as bundle:
        bundle.add(source, arcname="caddy")
    return archive


def digest_environment(archive: Path) -> dict[str, str]:
    return {
        "CADDY_UPGRADE_TEST_DIGESTS": "1",
        "CADDY_UPGRADE_SHA256": hashlib.sha256(archive.read_bytes()).hexdigest(),
        "CADDY_UPGRADE_SHA512": hashlib.sha512(archive.read_bytes()).hexdigest(),
    }


def run_tool(
    args: list[str],
    *,
    caddy_bin: Path,
    caddyfile: Path,
    backup_dir: Path,
    restart_cmd: Path,
    archive: Path | None = None,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    command = [
        "bash",
        str(SCRIPT),
        *args,
        "--caddy-bin",
        str(caddy_bin),
        "--caddyfile",
        str(caddyfile),
        "--backup-dir",
        str(backup_dir),
        "--restart-cmd",
        str(restart_cmd),
        "--no-setcap",
    ]
    if archive is not None:
        command.extend(["--archive", str(archive), "--arch", "amd64"])
    environment = os.environ.copy()
    if archive is not None:
        environment.update(digest_environment(archive))
    if extra_env:
        environment.update(extra_env)
    return subprocess.run(command, cwd=ROOT, text=True, capture_output=True, env=environment)


def fixture(tmp_path: Path) -> tuple[Path, Path, Path, Path, Path]:
    caddy_bin = tmp_path / "bin/caddy"
    caddy_bin.parent.mkdir()
    make_fake_caddy(caddy_bin, "v2.11.6")
    caddyfile = tmp_path / "Caddyfile"
    caddyfile.write_text("example.test { respond 200 }\n")
    backup_dir = tmp_path / "backups"
    restart_log = tmp_path / "restart.log"
    restart_cmd = tmp_path / "restart.sh"
    restart_cmd.write_text(f"#!/bin/sh\nprintf 'restart\\n' >> {restart_log!s}\n")
    restart_cmd.chmod(0o755)
    return caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log


def test_check_flags_caddy_8101_vulnerability(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, _ = fixture(tmp_path)

    result = run_tool(
        ["--check"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
    )

    assert result.returncode != 0
    assert "#8101" in result.stdout
    assert "Caddyfile validation: passed" in result.stdout


def test_upgrade_verifies_archive_backups_mode_and_restart(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = fixture(tmp_path)
    archive = make_archive(tmp_path)
    original = caddy_bin.read_bytes()
    original_mode = stat.S_IMODE(caddy_bin.stat().st_mode)

    result = run_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode == 0, result.stdout + result.stderr
    assert caddy_bin.read_text().startswith("#!/bin/sh")
    assert "v2.11.9" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert stat.S_IMODE(caddy_bin.stat().st_mode) == original_mode
    previous = (backup_dir / "previous").resolve()
    assert previous.joinpath("caddy").read_bytes() == original
    assert stat.S_IMODE(previous.joinpath("caddy").stat().st_mode) == original_mode
    assert restart_log.read_text() == "restart\n"


def test_tampered_archive_is_rejected_without_restart_or_change(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = fixture(tmp_path)
    archive = make_archive(tmp_path)
    tampered = tmp_path / "tampered.tar.gz"
    contents = bytearray(archive.read_bytes())
    contents[-1] ^= 0x01
    tampered.write_bytes(contents)
    original = caddy_bin.read_bytes()

    result = run_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=tampered,
        extra_env=digest_environment(archive),
    )

    assert result.returncode != 0
    assert "SHA-256 mismatch" in result.stderr
    assert caddy_bin.read_bytes() == original
    assert not backup_dir.exists()
    assert not restart_log.exists()


def test_invalid_caddyfile_aborts_before_live_binary_change(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = fixture(tmp_path)
    archive = make_archive(tmp_path)
    caddyfile.write_text("INVALID\n")
    original = caddy_bin.read_bytes()

    result = run_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode != 0
    assert "candidate Caddyfile validation failed" in result.stderr
    assert caddy_bin.read_bytes() == original
    assert not backup_dir.exists()
    assert not restart_log.exists()


def test_failed_post_check_auto_rolls_back(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = fixture(tmp_path)
    archive = make_archive(tmp_path)
    check_state = tmp_path / "check-state"
    post_check = tmp_path / "post-check.sh"
    post_check.write_text(
        f"""#!/bin/sh
count=0
if [ -f {check_state!s} ]; then count=$(cat {check_state!s}); fi
count=$((count + 1))
printf '%s' "$count" > {check_state!s}
[ "$count" -gt 1 ]
"""
    )
    post_check.chmod(0o755)

    result = run_tool(
        ["--upgrade", "--auto-rollback", "--post-check-cmd", str(post_check)],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )

    assert result.returncode != 0
    assert "Automatic rollback completed" in result.stdout
    assert "v2.11.6" in subprocess.check_output([str(caddy_bin), "version"], text=True)
    assert restart_log.read_text() == "restart\nrestart\n"
    assert check_state.read_text() == "2"


def test_explicit_rollback_restores_exact_previous_binary(tmp_path: Path) -> None:
    caddy_bin, caddyfile, backup_dir, restart_cmd, restart_log = fixture(tmp_path)
    archive = make_archive(tmp_path)
    original = caddy_bin.read_bytes()
    original_mode = stat.S_IMODE(caddy_bin.stat().st_mode)

    upgrade = run_tool(
        ["--upgrade"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        archive=archive,
    )
    assert upgrade.returncode == 0, upgrade.stdout + upgrade.stderr

    rollback = run_tool(
        ["--rollback"],
        caddy_bin=caddy_bin,
        caddyfile=caddyfile,
        backup_dir=backup_dir,
        restart_cmd=restart_cmd,
        extra_env={"CADDY_UPGRADE_TEST_DIGESTS": "0"},
    )

    assert rollback.returncode == 0, rollback.stdout + rollback.stderr
    assert caddy_bin.read_bytes() == original
    assert stat.S_IMODE(caddy_bin.stat().st_mode) == original_mode
    assert restart_log.read_text() == "restart\nrestart\n"
