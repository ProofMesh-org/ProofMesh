import os
import subprocess
from pathlib import Path

import pytest

from proofmesh.service import record
from proofmesh.verifier import VerifyResult
from lean_probe import lean_bin_dir, require_lean_toolchain, toolchain_tool
from pg_test_helpers import cleanup_active, install_harness

install_harness()


@pytest.fixture(autouse=True)
def _pg_test_isolation():
    install_harness()
    try:
        yield
    finally:
        cleanup_active()


def pytest_itemcollected(item):
    if "real_service" in getattr(item, "fixturenames", ()):
        item.add_marker(pytest.mark.uses_real_service)


@pytest.fixture
def checked_failure():
    """Seed the host's compiler observation for tests of downstream queue policy."""
    def seed(service, node_id, duration_ms=1):
        failure = VerifyResult(False, True, ["type mismatch"], "type mismatch", "", duration_ms, None, "lean", True)
        with service.db.transaction() as conn:
            epoch = conn.execute("SELECT lease_epoch FROM nodes WHERE node_id=?", (node_id,)).fetchone()[0]
            record(conn, node_id, epoch, failure)
    return seed


@pytest.fixture(scope="session")
def lean_project(tmp_path_factory):
    """Build the tiny imported library once with the same toolchain used to check it."""
    require_lean_toolchain()
    bin_dir = lean_bin_dir()
    lake = toolchain_tool("lake", bin_dir)
    if lake is None:
        pytest.skip("requires a usable Lean toolchain and Lake")
    search_path = os.pathsep.join((str(bin_dir), os.environ["PATH"]))
    project = tmp_path_factory.mktemp("lean-fixture")
    (project / "lakefile.toml").write_text(
        'name = "fixtures"\n[[lean_lib]]\nname = "Fixture"\nroots = ["Fixture", "Audit"]\n', encoding="utf-8"
    )
    # Core Lean needs only the syntax alias for the multiline lemma tests.
    # Each axiom audit examines the dependencies of the named theorem in this library.
    (project / "Fixture.lean").write_text(
        'open Lean.Parser.Command in\n'
        'macro mods:declModifiers "lemma " id:declId sig:declSig val:declVal : command =>\n'
        '  `($mods:declModifiers theorem $id $sig:declSig $val:declVal)\n',
        encoding="utf-8",
    )
    (project / "Audit.lean").write_text(
        'axiom untrusted : False\naxiom fixtureCustom : True\ntheorem placeholder : True := by sorry\n',
        encoding="utf-8",
    )
    subprocess.run([lake, "build", "Fixture"], cwd=project, env={**os.environ, "PATH": search_path},
                   check=True, timeout=120)
    return project, Path(lake)
