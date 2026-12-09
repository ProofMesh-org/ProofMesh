"""Importing the stdio proxy must not load the local Host runtime (issue #272)."""

import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
FORBIDDEN_MODULES = {
    "proofmesh.db",
    "proofmesh.service",
    "proofmesh.verifier",
    "proofmesh.verifier_pool",
    "proofmesh.server",
    "proofmesh.worker",
}


def test_importing_mcp_stdio_does_not_load_host_runtime():
    code = (
        "import json, sys\n"
        "import proofmesh.mcp_stdio\n"
        "import proofmesh.provider\n"
        "print(json.dumps(sorted(name for name in sys.modules if name.startswith('proofmesh'))))\n"
    )
    pythonpath = os.pathsep.join(filter(None, [str(ROOT), os.environ.get("PYTHONPATH")]))
    result = subprocess.run([sys.executable, "-c", code], cwd=ROOT, env={**os.environ, "PYTHONPATH": pythonpath},
                            text=True, capture_output=True, check=True, timeout=60)
    loaded = set(json.loads(result.stdout.strip().splitlines()[-1]))

    assert "proofmesh.mcp_stdio" in loaded
    assert loaded.isdisjoint(FORBIDDEN_MODULES), sorted(loaded & FORBIDDEN_MODULES)


def test_client_archive_lists_every_package_module():
    from proofmesh import client_download

    package = Path(__file__).resolve().parents[1] / "proofmesh"
    modules = {path.stem for path in package.glob("*.py")}
    assert modules <= set(client_download.MODULES), sorted(modules - set(client_download.MODULES))
