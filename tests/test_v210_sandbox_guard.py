"""Regression coverage for the 2.10 verifier and participant boundaries."""

import os
import shutil
import subprocess
import sys
import tempfile
from contextlib import closing
from pathlib import Path

import pytest

from proofmesh import cli, server, verifier, worker
from proofmesh.db import ProofMeshDB
from proofmesh.demo_task import MODULE
from proofmesh.merger import merge_task
from proofmesh.service import ProofMeshService, authenticated_as


@pytest.fixture
def lean436():
    pinned = Path.home() / ".elan/toolchains/leanprover--lean4---v4.36.0/bin"
    candidate = pinned / "lean" if (pinned / "lean").is_file() else shutil.which("lean")
    if not candidate or "version 4.36.0," not in subprocess.check_output([candidate, "--version"], text=True):
        pytest.skip("requires Lean 4.36.0")
    return Path(candidate).resolve().parent


def test_real_bwrap_proof_and_private_home(lean436, tmp_path):
    if not sys.platform.startswith("linux") or not shutil.which("bwrap"):
        pytest.skip("requires Linux bubblewrap")
    # Mimic an elan link to a specific installed toolchain.
    link = tmp_path / "linked-toolchain"
    link.symlink_to(lean436.parent, target_is_directory=True)
    project = tmp_path / "project"
    project.mkdir()
    (project / "lakefile.toml").write_text('name = "scopecheck"\n')
    subprocess.run([lean436 / "lake", "update"], cwd=project, check=True, timeout=30)
    checked = verifier.Verifier("lean", lean_bin=link / "bin", project_dir=project,
                                l1_sandbox="bwrap", require_l1_sandbox=True)
    assert checked.active_sandbox == "bwrap" and checked.use_systemd_scope
    result = checked.check_axioms("theorem scopeCheck : True := by trivial", "scopeCheck")
    assert result.ok and result.compiler_checked, result.diagnostic

    source = tmp_path / "Proof.lean"
    source.touch()
    cmd = verifier.build_l1_bwrap_command(source, lean_bin=link / "bin", project_dir=project,
                                          memory="512m", cpus=1, pids_limit=32)
    with tempfile.NamedTemporaryFile(dir=Path.home(), prefix=".proofmesh-test-") as probe:
        assert os.path.isfile(probe.name)
        # Keep every mount, limit and environment setting of the compiler invocation.
        payload = cmd.index("--chdir") + 2
        subprocess.run([*cmd[:payload], "/bin/sh", "-ec",
                        'test -f /tmp/proof.lean && test -f lakefile.toml && test ! -e "$1"',
                        "probe", probe.name], check=True, timeout=15)


@pytest.mark.skipif(not sys.platform.startswith("linux"), reason="Linux mount layout")
def test_bwrap_mounts_only_selected_paths(tmp_path, monkeypatch):
    home = tmp_path / "home"
    toolchain = home / ".elan/toolchains/selected"
    binary = toolchain / "bin"
    binary.mkdir(parents=True)
    (binary / "lake").touch(mode=0o700)
    (toolchain / "lib/lean").mkdir(parents=True)
    project = home / "project"
    project.mkdir()
    source = tmp_path / "Proof.lean"
    monkeypatch.setenv("HOME", str(home))

    def command(directory):
        return verifier.build_l1_bwrap_command(source, lean_bin=binary, project_dir=directory,
                                               memory="1g", pids_limit=32)

    cmd = command(project)
    binds = {(cmd[i + 1], cmd[i + 2]) for i, arg in enumerate(cmd) if arg == "--ro-bind"}
    runtime = {"/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc/ld.so.cache",
               "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/alternatives", "/etc/localtime"}
    expected = {(path, path) for path in runtime if Path(path).exists()}
    assert binds == expected | {(str(toolchain), str(toolchain)), (str(project), str(project)),
                                (str(source), "/tmp/proof.lean")}
    for broad in (Path("/"), home, home / ".ssh", home / ".config", toolchain.parent):
        with pytest.raises(ValueError, match="L1 sandbox mount"):
            command(broad)


def test_bwrap_requires_effective_scope(monkeypatch):
    monkeypatch.delenv("PROOFMESH_UNSAFE_HOST_L1", raising=False)
    monkeypatch.delenv("PROOFMESH_L1_IMAGE", raising=False)
    monkeypatch.setattr(sys, "platform", "linux")
    monkeypatch.setattr(shutil, "which", lambda name, **kw: "/bin/bwrap" if name == "bwrap" else None)
    probes = []

    def probe(command, systemd=False):
        if systemd:
            probes.append(command)
            return False
        return True

    monkeypatch.setattr(verifier, "_probe", probe)
    for mode in ["auto", "bwrap"]:
        for required in [False, True]:
            probes.clear()
            opts = dict(l1_sandbox=mode, require_l1_sandbox=required, l1_memory_limit="512m", l1_cpus=3, l1_pids_limit=40)
            with pytest.raises(ValueError, match="requires systemd-run"):
                verifier.Verifier("lean", **opts)
            assert all(prop in probes[0] for prop in ("MemoryMax=512M", "MemorySwapMax=0", "TasksMax=40", "CPUQuota=300%"))
            unsafe = verifier.Verifier("lean", unsafe_host_l1=True, **opts)
            assert unsafe.active_sandbox == "bwrap" and not unsafe.use_systemd_scope


def test_export_requires_explicit_host_opt_in(monkeypatch, capsys, tmp_path):
    monkeypatch.setenv("PROOFMESH_UNSAFE_HOST_L1", "1")
    monkeypatch.delenv("PROOFMESH_LEAN_BIN", raising=False)
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    source = "theorem exported : True := by trivial"
    monkeypatch.setattr(cli, "read_payload", lambda *args: dict(merged_source=source, module_name="exported",
                                                               allowed_imports=[]))
    compiled = []

    def compile_source(self, *args):
        compiled.append(self.active_sandbox)
        return [], True, None

    monkeypatch.setattr(verifier.Verifier, "_compile", compile_source)
    target = tmp_path / "export.lean"
    args = ["export-merged", "task", "--db", str(tmp_path / "board"), "--check-axioms", "--out", str(target)]
    for mode in ([], ["--l1-sandbox", "none"]):
        assert cli.main(args + mode) == 1
        assert "--unsafe-host-l1" in capsys.readouterr().err
        assert not compiled and not target.exists()
    assert cli.main([*args, "--unsafe-host-l1"]) == 0
    assert compiled == ["none"] and target.read_text() == source
    assert "L1 sandbox: none" in capsys.readouterr().err


def test_real_merge_local_instance_is_invisible_to_sibling(lean436):
    task = dict(module_name="Conjectures.Demo.Scope", frozen_statement="True",
                shared_prelude="class Marker : Prop where\n  holds : True")
    root = dict(node_id="root", parent_node_id=None, status="DECOMPOSED", statement="True", imports=[],
                glue_proof="by exact second")
    first = dict(node_id="first", parent_node_id="root", status="VERIFIED", statement="True", imports=[],
                 verified_helpers="section\ninstance : ProofMesh.Shared.Marker := ⟨True.intro⟩\n"
                                  "example : ProofMesh.Shared.Marker := inferInstance\nend",
                 verified_body="by trivial")
    second = dict(first, node_id="second", verified_helpers="",
                  verified_body="by\n  fail_if_success have h : ProofMesh.Shared.Marker := inferInstance\n  trivial")
    assert merge_task(task, [root, first, second]).errors == ["global instance or export in fragment"]
    first["verified_helpers"] = first["verified_helpers"].replace("instance :", "local instance :")
    merged = merge_task(task, [root, first, second])
    assert merged.ok, merged.errors
    assert merged.source.index("namespace ProofMesh.Node_first") < merged.source.index("namespace ProofMesh.Node_second")
    checked = verifier.Verifier("lean", lean_bin=lean436).check_axioms(merged.source, task["module_name"])
    assert checked.ok and checked.compiler_checked, checked.diagnostic


def test_worker_ignores_unsafe_host_environment(monkeypatch):
    """A leftover EnvironmentFile variable must not turn off the worker's sandbox requirement."""
    monkeypatch.setenv("PROOFMESH_UNSAFE_HOST_L1", "1")
    for name in ("PROOFMESH_LEAN_BIN", "PROOFMESH_L1_IMAGE", "PROOFMESH_L2_IMAGE", "PROOFMESH_L1_SANDBOX"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    with pytest.raises(ValueError, match="unsandboxed L1"):
        worker.VerifierWorker("http://localhost", backend="lean")
    explicit = worker.VerifierWorker("http://localhost", backend="lean", unsafe_host_l1=True)
    assert explicit.verifier.active_sandbox == "none" and explicit.verifier.unsafe_host_l1


def test_host_ignores_unsafe_host_environment(monkeypatch):
    """The Host compiles source submitted by remote members, so a leftover EnvironmentFile
    variable must not be able to drop its sandbox requirement either."""
    monkeypatch.setenv("PROOFMESH_UNSAFE_HOST_L1", "1")
    for name in ("PROOFMESH_LEAN_BIN", "PROOFMESH_L1_IMAGE", "PROOFMESH_L2_IMAGE"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    # server.py builds its Verifier with allow_unsafe_host_env=False, so the Host refuses to start
    # unsandboxed even though the variable is set.
    with pytest.raises(ValueError, match="unsandboxed L1"):
        verifier.Verifier("lean", l1_sandbox="none", require_l1_sandbox=True, allow_unsafe_host_env=False)
    # ...and server.py really does opt out at the Host construction site.
    source = Path(server.__file__).read_text(encoding="utf-8")
    call = source.split("verifier = local_verifier(args.verifier_backend", 1)[1].split("service = ProofMeshService", 1)[0]
    assert "allow_unsafe_host_env=False" in call


def test_direct_verifier_still_honours_unsafe_host_environment(monkeypatch):
    """A directly constructed Verifier keeps honouring the variable: the CI real-Lean job and
    local single-operator runs depend on it, and only the Host and worker opt out."""
    monkeypatch.setenv("PROOFMESH_UNSAFE_HOST_L1", "1")
    for name in ("PROOFMESH_LEAN_BIN", "PROOFMESH_L1_IMAGE", "PROOFMESH_L2_IMAGE"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    direct = verifier.Verifier("lean", l1_sandbox="none")
    assert direct.unsafe_host_l1 and direct.active_sandbox == "none"


def test_create_task_enforces_local_sandbox_policy(tmp_path, monkeypatch):
    monkeypatch.setattr(verifier.Verifier, "_compile", lambda self, *args, **kwargs: ([], True, None))
    monkeypatch.setattr(shutil, "which", lambda *args, **kwargs: None)
    for name in ("PROOFMESH_TOKEN", "PROOFMESH_TOKENS_FILE", "PROOFMESH_L2_IMAGE",
                 "PROOFMESH_L1_IMAGE", "PROOFMESH_L1_SANDBOX"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.delenv("PROOFMESH_UNSAFE_HOST_L1", raising=False)
    children = [{"node_id": "a", "statement": "True"}, {"node_id": "b", "statement": "True"}]
    with closing(ProofMeshDB(tmp_path / "board.db")) as db:
        service = ProofMeshService(db, verifier.Verifier("lean"))
        assert service.verifier.active_sandbox == "none"
        with authenticated_as("planner", "alice"):
            for compile_args in (dict(child_specs=children, glue_proof="by exact a"),
                                 dict(shared_prelude="class Marker : Prop where\n  holds : True")):
                with pytest.raises(ValueError, match="unsandboxed L1"):
                    service.create_task(MODULE, "True", **compile_args)
            with pytest.raises(ValueError, match="unsandboxed L1"):
                service.create_task(MODULE, "True", task_id="plain", root_node_id="plainRoot")
        # A single-member board without credentials still compiles its own glue.
        assert service.create_task(MODULE, "True", task_id="solo", root_node_id="soloRoot",
                                   child_specs=children, glue_proof="by exact a")["status"] == "ACTIVE"
