"""Import-boundary and CLI entrypoint guards for the retained Python core."""

from __future__ import annotations

import subprocess
import sys

FORBIDDEN_COMPILER_MODS = (
    "proofmesh.verifier",
    "proofmesh.goldbach",
    "proofmesh.verifier_inventory",
)


def _assert_import_does_not_load(module: str, forbidden: tuple[str, ...]) -> None:
    code = (
        f"import sys, {module}; "
        f"loaded = [name for name in {forbidden!r} if name in sys.modules]; "
        "assert not loaded, loaded"
    )
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_db_and_goldbach_modules_do_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.verifier_modules", ("proofmesh.verifier", "proofmesh.verifier_inventory"))
    _assert_import_does_not_load("proofmesh.goldbach_runtime", FORBIDDEN_COMPILER_MODS)
    _assert_import_does_not_load("proofmesh.goldbach_host", FORBIDDEN_COMPILER_MODS)


def test_db_and_import_gap_import_boundaries():
    try:
        import psycopg  # noqa: F401
    except ModuleNotFoundError:
        return
    _assert_import_does_not_load("proofmesh.db", FORBIDDEN_COMPILER_MODS)
    _assert_import_does_not_load("proofmesh.import_gap", ("proofmesh.verifier",))


def test_cli_version_entrypoint():
    result = subprocess.run([sys.executable, "-m", "proofmesh.cli", "--version"], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip().startswith("proofmesh ")
