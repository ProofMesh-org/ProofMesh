"""Inventory contracts for the Worker's own Lake project."""

import hashlib
import sys
from contextlib import ExitStack
from pathlib import Path

import pytest

from proofmesh import verifier_inventory
from proofmesh.overlays import overlay_profile
from proofmesh.verifier_modules import module_build_digest
from proofmesh.worker import VerifierWorker


pytestmark = pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux verifier image")


@pytest.fixture
def container_worker(tmp_path):
    project = tmp_path / "project"
    lean_bin = tmp_path / "bin"
    lean_bin.mkdir()
    lake = lean_bin / "lake"
    lake.write_text("""#!/bin/sh
set -eu
[ "$1" = env ]
shift
export LEAN_PATH='build/first lib:build/second'
export LEAN_SYSROOT=toolchain
if [ "$#" -eq 0 ]; then
    exec env
fi
exec "$@"
""", encoding="utf-8")
    lake.chmod(0o755)

    artifacts = {
        "build/first lib/Toy/Base.olean": b"base",
        "build/first lib/Toy/Base.olean.private": b"private",
        "build/first lib/Toy/Base.olean.server": b"server",
        "build/first lib/Toy/Base.ir": b"ir",
        "build/second/Toy/Base.olean": b"shadowed",
        "build/second/Toy/Other.olean": b"other",
        "build/second/Mathlib.olean": b"mathlib",
        "build/second/Mathlib/Extra.olean": b"not-an-extension",
        "toolchain/lib/lean/Lean.olean": b"toolchain",
    }
    for relative, content in artifacts.items():
        path = project / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
    (project / "lean-toolchain").write_text("leanprover/lean4:v4.36.0\n", encoding="utf-8")
    (project / "lake-manifest.json").write_text(
        '{"packages":[{"name":"mathlib","rev":"' + "a" * 40 + '"}]}', encoding="utf-8",
    )
    return VerifierWorker(
        "https://example.invalid", token="fixture", backend="lean", tier="heavy", admission=True,
        project_dir=str(project), lean_bin=str(lean_bin), l1_sandbox="none", sandbox_external=True,
        selfcheck_interval=0, overlay_cache=tmp_path / "overlays",
    )


def build_ref(name, *artifacts):
    return f"{name}@{module_build_digest([(suffix, hashlib.sha256(content).hexdigest()) for suffix, content in artifacts])}"


def test_container_heartbeat_reports_build_identifiers(container_worker, monkeypatch):
    posted = {}

    def post(path, payload):
        assert path == "heartbeat"
        posted.update(payload["capabilities"])
        return {}

    monkeypatch.setattr(container_worker, "_post", post)
    container_worker._heartbeat()
    expected = [
        build_ref("Lean", (".olean", b"toolchain")),
        build_ref("Toy.Base", (".olean", b"base"), (".olean.private", b"private"),
                  (".olean.server", b"server"), (".ir", b"ir")),
        build_ref("Toy.Other", (".olean", b"other")),
    ]
    assert posted["modules"] == ["Lean", "Toy.Base", "Toy.Other"]
    assert posted["mathlib_available"]
    assert posted["module_builds"] == posted["l2_module_builds"] == posted["certificate_module_builds"] == expected

    with ExitStack() as stack:
        overlays, identity = container_worker._job_overlays({"required_modules": [expected[1]]}, stack)
    assert overlays == []
    assert identity == posted["local_environment_id"]

    job = {
        "kind": "L1",
        "overlay_profile": overlay_profile(posted["toolchain"], posted["mathlib_rev"]),
        "required_imports": [expected[1]],
        "overlay_modules": [],
    }
    assert job["overlay_profile"] is not None
    with ExitStack() as stack:
        assert container_worker._job_overlays(job, stack) == ([], None)
    path = Path(container_worker.verifier.project_dir) / "build/first lib/Toy/Base.ir"
    path.write_bytes(b"changed")
    with ExitStack() as stack, pytest.raises(ValueError, match="static extension build differs"):
        container_worker._job_overlays(job, stack)


def test_container_targeted_scan_rehashes_only_requested_modules(container_worker, monkeypatch):
    verifier = container_worker.verifier
    run_compiler = verifier_inventory.run_compiler
    calls = []

    def count_scan(command, **options):
        if command[:3] == ["lake", "env", "sh"]:
            calls.append(tuple(command[6:]))
        return run_compiler(command, **options)

    monkeypatch.setattr(verifier_inventory, "run_compiler", count_scan)
    before = verifier_inventory.local_inventory(verifier)
    assert verifier_inventory.local_inventory(verifier) == before
    assert calls == [("--stamp",), (), ("--stamp",)]

    project = Path(verifier.project_dir)
    (project / "build/second/Toy/Other.olean").write_bytes(b"changed")
    selected = verifier_inventory.local_inventory(verifier, required_modules=["Toy.Other"])
    assert selected["modules"] == ["Toy.Other"]
    assert selected["module_builds"] == [build_ref("Toy.Other", (".olean", b"changed"))]
    assert calls[-1] == ("Toy/Other",)

    full = verifier_inventory.local_inventory(verifier)
    assert selected["module_builds"][0] in full["module_builds"]
    assert calls[-2:] == [("--stamp",), ()]


def test_unsandboxed_discovery_preserves_module_name_only_inventory(container_worker):
    verifier = container_worker.verifier
    verifier.unsafe_host_l1 = False
    inventory = verifier_inventory.local_inventory(verifier)
    assert inventory["modules"] == ["Lean", "Toy.Base", "Toy.Other"]
    assert "module_builds" not in inventory
