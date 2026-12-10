"""Import-boundary guards for the Host/verifier split."""

import subprocess
import sys


FORBIDDEN = (
    "proofmesh.verifier",
    "proofmesh.verifier_environment",
    "proofmesh.goldbach",
    "proofmesh.verifier_inventory",
)


def _assert_import_does_not_load(module, forbidden):
    code = (
        f"import sys, {module}; "
        f"loaded = [name for name in {forbidden!r} if name in sys.modules]; "
        "assert not loaded, loaded"
    )
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_db_import_does_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.db", FORBIDDEN)


def test_admin_import_does_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.admin", FORBIDDEN)


def test_verifier_modules_import_does_not_load_verifier():
    _assert_import_does_not_load("proofmesh.verifier_modules", ("proofmesh.verifier", "proofmesh.verifier_inventory"))


def test_verifier_pool_import_does_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.verifier_pool", FORBIDDEN)


def test_import_gap_import_does_not_load_verifier():
    _assert_import_does_not_load("proofmesh.import_gap", ("proofmesh.verifier",))


def test_server_import_does_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.server", FORBIDDEN)
