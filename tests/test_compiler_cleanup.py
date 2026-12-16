"""A successful compiler launcher must also stop its redirected child process."""

import os
from pathlib import Path
import sys
import time

import pytest

from proofmesh import verifier as verifier_module


@pytest.mark.parametrize("local", [True, False])
@pytest.mark.parametrize("bounded", [True, False])
def test_successful_launcher_cleans_up_child_with_redirected_output(tmp_path, local, bounded):
    child = "import os, sys, time; from pathlib import Path; p = Path(sys.argv[1]); tmp = p.with_suffix('.tmp'); tmp.write_text(str(os.getpid())); os.replace(tmp, p); time.sleep(60)"
    ready = tmp_path / "child.pid"
    parent = ("import subprocess, sys, time; from pathlib import Path; "
              "subprocess.Popen([sys.executable, '-S', '-c', sys.argv[1], sys.argv[2]], "
              "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); "
              "exec('while not Path(sys.argv[2]).exists(): time.sleep(0.02)'); "
              "print('parent done', flush=True)")
    with (tmp_path / "output.log").open("wb+") as output:
        code, _ = verifier_module.run_compiler([sys.executable, "-S", "-c", parent, child, str(ready)],
                                               output=output, cwd=tmp_path, timeout=15, local=local,
                                               max_output_bytes=4096 if bounded else None)
        output.seek(0)
        assert b"parent done" in output.read()
    assert code == 0
    _assert_child_stopped(int(ready.read_text()))


def _assert_child_stopped(pid):
    """Check process termination, not a marker written on a schedule."""
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel.OpenProcess.restype = wintypes.HANDLE
        kernel.WaitForSingleObject.argtypes = (wintypes.HANDLE, wintypes.DWORD)
        kernel.WaitForSingleObject.restype = wintypes.DWORD
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        kernel.CloseHandle.restype = wintypes.BOOL
        handle = kernel.OpenProcess(0x00100000, False, pid)  # SYNCHRONIZE
        if not handle:
            assert ctypes.get_last_error() == 87, "cannot inspect child process"
            return  # PID no longer exists
        try:
            assert kernel.WaitForSingleObject(handle, 5000) == 0, "compiler child still running"
        finally:
            kernel.CloseHandle(handle)
    else:
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            if sys.platform.startswith("linux"):
                try:
                    # An unreaped orphan zombie has terminated and uses no CPU.
                    if Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[-1].split()[0] == "Z":
                        return
                except (FileNotFoundError, ProcessLookupError):
                    # procfs may return ESRCH if the process exits during the read.
                    return
            time.sleep(0.02)
        pytest.fail("compiler child still running")


@pytest.mark.parametrize("l2", [False, True])
def test_compiler_diagnostics_over_limit_cannot_be_verified(tmp_path, monkeypatch, l2):
    verifier = verifier_module.Verifier("lean", project_dir=tmp_path, l1_sandbox="none",
                                        unsafe_host_l1=True, compile_lock_path=tmp_path / "limit.lock")
    run = verifier_module.run_compiler
    monkeypatch.setattr(verifier_module, "MAX_COMPILER_LOG_BYTES", 4096, raising=False)
    sizes = []

    def noisy_compiler(command, **options):
        # A clean-looking prefix and a zero exit must not certify an incomplete log.
        prefix = f'"{verifier_module.LEAN_START_MARKER}" : String\n'
        fake = "import sys; sys.stdout.write(" + repr(prefix) + " + 'x' * 200000)"
        result = run([sys.executable, "-I", "-c", fake], **options)
        sizes.append(options["output"].seek(0, os.SEEK_END))
        return result

    monkeypatch.setattr(verifier_module, "run_compiler", noisy_compiler)
    errors, checked, _ = verifier._compile("theorem goal : True := by trivial", l2, False)
    assert sizes == [4096]
    assert not checked and errors and "resource limit" in errors[0]
    if not l2:
        result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True", allow_sorry=True)
        assert not result.ok and not result.compiler_checked
        assert result.execution_class == "RESOURCE_LIMIT"
        assert not result.counts_toward_job_outcome


@pytest.mark.parametrize("operation", ["build", "certificate", "overlay"])
def test_other_compiler_jobs_bound_diagnostics_and_release_capacity(tmp_path, monkeypatch, operation):
    verifier = verifier_module.Verifier("lean", project_dir=tmp_path, l1_sandbox="none",
                                        unsafe_host_l1=True, compile_lock_path=tmp_path / "limit.lock")
    monkeypatch.setattr(verifier_module, "verify_toolchain_baseline", lambda *args: None)

    def compile_fixture(command, *, output, **options):
        assert verifier._compile_slots.active == 1
        assert options["max_output_bytes"] == verifier_module.MAX_COMPILER_LOG_BYTES
        options["on_truncate"]()
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    with pytest.raises(OSError, match="resource limit"):
        if operation == "build":
            verifier.build_module("Toy.Module", None, {})
        elif operation == "certificate":
            with (tmp_path / "certificate.log").open("wb+") as log:
                verifier.certificate_export(["sh", "-c", "true"], root=tmp_path, log=log)
        else:
            verifier.compile_overlay(tmp_path, tmp_path, Path("Toy"), [])
    assert verifier._compile_slots.active == 0


@pytest.mark.parametrize("imports,personal,budget", [
    (("Lean",), False, 20), (("Lean",), True, 60), (("Mathlib",), False, 180),
    (("Mathlib",), True, 180), (("Mathlib.Data.Nat.Basic",), False, 180),
])
def test_cold_mathlib_probe_has_time_to_load(tmp_path, monkeypatch, imports, personal, budget):
    monkeypatch.delenv("PROOFMESH_PARTICIPANT", raising=False)
    verifier = verifier_module.Verifier("lean", project_dir=tmp_path, l1_sandbox="none",
                                        unsafe_host_l1=True, compile_lock_path=tmp_path / "probe.lock")
    def probe(*args, deadline, **kwargs):
        # The verifier hands the probe `deadline = t0 + budget`. When the
        # probe fires at ~t0 the subtraction `(t0 + budget) - t0` can round
        # a few ulps ABOVE budget, so the upper bound carries a 1us
        # tolerance; a deadline that is genuinely over-issued still fails.
        assert budget - 1 < deadline - time.monotonic() <= budget + 1e-6
        return [], True, None
    monkeypatch.setattr(verifier, "_compile", probe)
    verifier.check_environment(imports=imports, personal=personal)


def test_log_cap_includes_exact_boundary_but_rejects_next_byte(tmp_path, monkeypatch):
    monkeypatch.setattr(verifier_module, "MAX_COMPILER_LOG_BYTES", 8192)
    with (tmp_path / "boundary.log").open("wb+") as log:
        def run(size):
            return verifier_module._run_with_log_limit(
                [sys.executable, "-I", "-c", f"import sys; sys.stdout.buffer.write(b'x' * {size})"],
                output=log, cwd=tmp_path, timeout=10, local=True,
            )

        code, _ = run(8192)
        assert code == 0 and log.tell() == 8192
        log.seek(0)
        log.truncate()
        with pytest.raises(OSError, match="resource limit"):
            run(8193)
        assert log.tell() == 8192


def test_selfcheck_lean_version_regex_handles_windows_crlf(tmp_path, monkeypatch):
    verifier = verifier_module.Verifier("lean", project_dir=tmp_path, l1_sandbox="none",
                                        unsafe_host_l1=True, compile_lock_path=tmp_path / "crlf.lock")

    def fake_run(cmd, *, output, **kwargs):
        output.write(b"ProofMeshSelfcheckLean:4.36.0\r\n'proofMeshSelfcheck' does not depend on any axioms\r\n")
        return 0, 1.0

    monkeypatch.setattr(verifier_module, "run_compiler", fake_run)
    errors, compiled, version = verifier.check_environment(imports=("Lean",), personal=True)
    assert errors == []
    assert compiled is True
    assert version == "4.36.0"
