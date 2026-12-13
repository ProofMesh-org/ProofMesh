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
