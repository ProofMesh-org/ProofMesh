"""Import-boundary guard for the retained Python Worker core."""

from __future__ import annotations

import subprocess
import sys

def _assert_import_does_not_load(module: str, forbidden: tuple[str, ...]) -> None:
    code = (f"import sys, {module}; " f"loaded = [name for name in {forbidden!r} if name in sys.modules]; " "assert not loaded, loaded")
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr

def test_verifier_modules_do_not_load_compiler_modules():
    _assert_import_does_not_load("proofmesh.verifier_modules", ("proofmesh.verifier", "proofmesh.verifier_inventory"))
