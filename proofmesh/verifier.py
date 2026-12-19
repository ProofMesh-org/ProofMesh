"""Static checks, in-process Lean compilation and opt-in local sandboxing.

The Worker runs inside the verifier image, so the container is the sandbox: L1, L2,
certificate export and admission probes all execute ``lake env lean`` in this process
instead of spawning sibling containers. Only the bare-metal path can still wrap a
compile in ``bwrap``/``systemd-run``; that path never uses Docker.
"""

import hashlib
import logging
import math
import ntpath
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import asdict, dataclass
from functools import lru_cache
from pathlib import Path

from .capacity import Capacity, CompileLock, WorkspaceLock, sample_memory
from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled
from .guard import (check_lean_source, check_scoped_fragment, normalize_sublemma_hygiene,
                    signature_present, visible_source)
from .local_config import build_lean_env, find_lake_in_dir
from .timeouts import configured_timeout
from .verifier_contract import (DECLARATION_NAME, EXECUTION_CLASSES, FAILURE_ORIGINS, LEAN_DIAGNOSTIC_HEADER, OLEAN_PATH,
                                LEAN_ERROR, LEGACY_TEMP_CANDIDATE, LEAN_OPTIONS, MAX_DIAGNOSTIC_CHARS,
                                MISSING_OBJECT, NO_VERIFIER_CAPACITY, RESULT_EXECUTION_FIELDS,
                                RESULT_FAILURE_FIELDS, RESULT_TIMING_FIELDS, STANDARD_AXIOMS,
                                UNREADABLE_OBJECT, VerificationChecks, VerifyResult, _diagnostic_paths,
                                _legacy_truncated_warnings, apply_execution_class,
                                capture_diagnostic_paths, dependency_object_failure,
                                direct_import_missing_object, is_proof_diagnostic, lean_error_context,
                                prepare_source, resolve_audit_target)

BENCHMARK_SCOPE = "ProofMeshBenchmarkCandidate"
BENCHMARK_CONTRACT = "ProofMeshBenchmarkContract"
MAX_BENCHMARK_LOG_BYTES = 1024 * 1024
# Per invocation. Keep additional room for normal Lake build and dependency output.
MAX_COMPILER_LOG_BYTES = 8 * 1024 * 1024
COMPILER_OUTPUT_LIMIT = "compiler diagnostic resource limit exceeded or output incomplete"
LEAN_START_MARKER = "ProofMeshBenchmarkLeanStarted"
_overlay_paths = ContextVar("lean_overlay_paths", default=())
_overlay_image = ContextVar("lean_overlay_image", default=None)


_compile_evidence = ContextVar("lean_compile_evidence", default=None)
_resource_evidence = ContextVar("lean_resource_evidence", default=None)


@contextmanager
def capture_resource_evidence():
    """Collect per-compile cgroup counters without widening the compiler signature."""
    evidence = {}
    token = _resource_evidence.set(evidence)
    try:
        yield evidence
    finally:
        _resource_evidence.reset(token)


@contextmanager
def lean_overlays(paths, image_id=None):
    token = _overlay_paths.set(tuple(paths))
    image_token = _overlay_image.set(image_id)
    try:
        yield
    finally:
        _overlay_paths.reset(token)
        _overlay_image.reset(image_token)

_worker_lease = ContextVar("worker_compile_lease", default=None)


class VerificationCancelled(subprocess.SubprocessError):
    """The Host revoked the worker's compile lease."""


def verification_process_error(exc):
    """Stable receipt text. Exceptions can contain the entire argv and local paths."""
    if isinstance(exc, (subprocess.TimeoutExpired, TimeoutError)):
        return "compiler timeout expired"
    if isinstance(exc, VerificationCancelled):
        return "verification lease revoked"
    if isinstance(exc, ConnectionError):
        return "verification transport error"
    if isinstance(exc, subprocess.CalledProcessError):
        return "Toolkit preflight did not complete"
    return "compiler failed to launch or complete"


@contextmanager
def compile_lease(cancelled, remaining_seconds=None):
    deadline = None if remaining_seconds is None else time.monotonic() + remaining_seconds
    token = _worker_lease.set((cancelled, deadline))
    try:
        yield
    finally:
        _worker_lease.reset(token)


def missing_object_root(path, module):
    """Map a missing module object to its top-level package object."""
    normalized = path.replace("\\", "/").removesuffix(".private").removesuffix(".server")
    marker = "/lib/lean/"
    if marker not in normalized:
        return None
    library, _ = normalized.split(marker, 1)
    root = module.partition(".")[0]
    return f"{library}{marker}{root}.olean"


def root_package_built(path, module):
    """Check the package root in the compiler's own (local) filesystem namespace."""
    root = missing_object_root(path, module)
    return root is not None and Path(root).is_file()


def _sandbox_timeouts(total_timeout, *, max_kill_after=5, max_grace=15):
    """Split total_timeout into (inner, kill_after, outer) with inner + kill_after < outer."""
    if total_timeout >= max_kill_after + 6:
        kill_after = max_kill_after
        grace = max(kill_after + 3, min(max_grace, total_timeout // 10))
        inner = total_timeout - grace
        outer = total_timeout
    elif total_timeout >= 3:
        kill_after = min(max_kill_after, max(1, total_timeout // 4))
        teardown = max(1, min(3, (total_timeout - kill_after) // 3))
        inner = max(1, total_timeout - kill_after - teardown)
        outer = max(total_timeout, inner + kill_after + 1)
    else:
        inner = 1
        kill_after = 1
        outer = inner + kill_after + 1
    return inner, kill_after, outer


def _bwrap_overlay_command(source, paths, build, *, lean_options):
    """Bind overlay artifacts and the candidate source into the bwrap root."""
    mounts = []
    search = []

    def mount(host, guest, readonly=True):
        mounts.extend(("--ro-bind" if readonly else "--bind", str(Path(host).resolve()), guest))

    for index, path in enumerate(paths):
        guest = f"/tmp/proofmesh-overlay-{index}"
        mount(path, guest)
        search.append(guest)
    if build is None:
        mount(source, "/tmp/proof.lean")
        compile_args = [*lean_options, "/tmp/proof.lean"]
    else:
        output, relative = build
        mount(source, "/tmp/proofmesh-source")
        mount(output, "/tmp/proofmesh-output", readonly=False)
        name = relative.as_posix()
        compile_args = [*lean_options, "-R", "/tmp/proofmesh-source", "-o",
                        f"/tmp/proofmesh-output/{name}.olean", f"/tmp/proofmesh-source/{name}.lean"]
    lean = ["lean", *compile_args]
    if search:
        lean = ["sh", "-c", 'export LEAN_PATH="$1${LEAN_PATH:+:$LEAN_PATH}"; shift; exec "$@"',
                "proofmesh-overlays", ":".join(search), *lean]
    return mounts, lean


SLOT_MEMORY_FRACTION = 0.85
L2_MEMORY_LIMIT = "12g"
L2_CPUS = 6
_MEMORY_UNITS = {"g": 1024 ** 3, "m": 1024 ** 2}


def memory_bytes(value):
    """Parse a configured hard memory limit (``8g``/``512m``) into bytes."""
    match = re.fullmatch(r"([0-9]+)([gGmM])", str(value))
    if match is None or not match[1].strip("0"):
        raise ValueError("memory limit must be a positive size such as 8g or 512m")
    return int(match[1]) * _MEMORY_UNITS[match[2].lower()]


def slot_memory_mb(hard_limit, fraction=SLOT_MEMORY_FRACTION):
    """Per-slot Lean ``-M`` budget: the hard cap with headroom for the launcher."""
    return max(1, int(memory_bytes(hard_limit) * fraction) // (1024 ** 2))


def cgroup_v2_dir(proc=Path("/proc"), root=Path("/sys/fs/cgroup")):
    """Return this process's cgroup v2 directory, or None on v1/unsupported hosts."""
    try:
        lines = (proc / "self/cgroup").read_text().splitlines()
    except OSError:
        return None
    for line in lines:
        hierarchy, _, membership = line.partition(":")
        if hierarchy != "0" or not membership.startswith(":"):
            continue
        directory = root / membership.partition(":")[2].lstrip("/")
        return directory if directory.is_dir() else None
    return None


def cgroup_v2_cores(proc=Path("/proc"), root=Path("/sys/fs/cgroup")):
    """CPU cores granted to this container: min(host CPUs, cgroup v2 ``cpu.max``)."""
    cores = os.cpu_count() or 1
    directory = cgroup_v2_dir(proc, root)
    if directory is not None:
        try:
            quota, period = (directory / "cpu.max").read_text().split()
            if quota != "max":
                cores = min(cores, max(1, math.ceil(int(quota) / int(period))))
        except (OSError, ValueError, ZeroDivisionError):
            pass
    return max(1, cores)


def _cgroup_counter(path):
    try:
        return int(path.read_text().strip())
    except (OSError, ValueError):
        return None


def _thread_failure_limits():
    """Best-effort snapshot after the failed child exits, not proof of saturation."""
    limits = {}
    group = cgroup_v2_dir()
    if group is not None:
        for counter in ("pids.current", "pids.max"):
            value = _cgroup_counter(group / counter)
            if value is not None:
                limits[counter.replace(".", "_")] = value
    try:
        import resource
        soft, _ = resource.getrlimit(resource.RLIMIT_NPROC)
        if soft != resource.RLIM_INFINITY:
            limits["rlimit_nproc"] = soft
    except (ImportError, AttributeError, OSError, ValueError):
        pass
    return limits


def _cgroup_event(path):
    """Read one ``key value`` counter (``oom_kill``) from memory.events/oom_control."""
    try:
        lines = path.read_text().splitlines()
    except OSError:
        return None
    for line in lines:
        key, _, value = line.partition(" ")
        if key == "oom_kill":
            try:
                return int(value.strip())
            except ValueError:
                return None
    return None


LEAN_MEMORY_LIMIT_ABORT = re.compile(
    r"^libc\+\+abi: terminating due to uncaught exception of type lean::memory_exception: "
    r"excessive memory consumption detected at '[^'\r\n]+' "
    r"\(potential solution: increase memory consumption threshold\)\r?$",
    re.M,
)
OUT_OF_MEMORY = re.compile(r"\bout of memory\b", re.I)


def lean_memory_limit_diagnostic(diagnostic, code):
    # On POSIX, Lake reports a child SIGABRT as exit status 134.
    if code in (134, -signal.SIGABRT) and (match := LEAN_MEMORY_LIMIT_ABORT.search(diagnostic)):
        return "Lean reached its configured memory limit (-M)\n" + match[0].rstrip("\r")
    return None


def reported_out_of_memory(diagnostic):
    """A container kill may not surface as exit 137; Lean still prints the reason."""
    return bool(OUT_OF_MEMORY.search(diagnostic or ""))


def cgroup_v2_memory(directory=None):
    """Read memory high-water/usage and the OOM counter from this cgroup v2 group.

    Inside the verifier container the compiler runs in the Worker's own cgroup, so
    ``memory.peak``/``memory.current``/``memory.events`` replace the old in-container
    wrapper script. v1 and non-Linux hosts return None and keep the ``wait4`` fallback.
    """
    directory = cgroup_v2_dir() if directory is None else directory
    if directory is None or not directory.is_dir():
        return None
    events = directory / "memory.events"
    if not events.is_file():
        events = directory / "memory.oom_control"
    peak = directory / "memory.peak"
    if not peak.is_file():
        peak = directory / "memory.max_usage_in_bytes"
    return dict(peak=_cgroup_counter(peak), current=_cgroup_counter(directory / "memory.current"),
                oom_kill=_cgroup_event(events))


def cgroup_memory_evidence(before, after):
    """Resource evidence for one compile, or None when cgroup v2 is unavailable."""
    if not before or not after:
        return None
    evidence = {}
    if after.get("peak") is not None:
        evidence["memory_peak_mb"] = round(after["peak"] / (1024 ** 2), 2)
    if after.get("current") is not None:
        evidence["memory_current_mb"] = round(after["current"] / (1024 ** 2), 2)
    if after.get("oom_kill") is not None and before.get("oom_kill") is not None:
        evidence["cgroup_oom_kill"] = max(0, after["oom_kill"] - before["oom_kill"])
    return evidence or None


@dataclass
class _CompileUsage:
    peak_rss_mb: float | None = None
    container_startup_ms: int | None = None
    lean_compile_ms: int | None = None
    cgroup_oom_kill: int | None = None


def _scope_env(env):
    return {**env, **{k: os.environ[k] for k in ("XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS") if k in os.environ}}


@lru_cache(maxsize=4)
def _probe(command, systemd=False):
    env = build_lean_env()
    try:
        return subprocess.run(command, env=_scope_env(env) if systemd else env, timeout=5,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    except (OSError, subprocess.TimeoutExpired):
        return False


_BWRAP_RUNTIME = ("/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc/ld.so.cache",
                  "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/alternatives", "/etc/localtime")


def _bwrap_rootfs(executable="bwrap"):
    command = [executable, "--unshare-all", "--clearenv", "--tmpfs", "/", "--dev", "/dev",
               "--proc", "/proc", "--tmpfs", "/tmp", "--die-with-parent"]
    for path in _BWRAP_RUNTIME:
        if Path(path).exists():
            command += ["--ro-bind", path, path]
    return command


# systemd may accept resource properties for a controller that isn't delegated.
# Check the kernel's limits inside the actual scope before starting any payload.
_SCOPE_EXEC = """
import os
import sys
from pathlib import Path

memory, pids, cpus = map(int, sys.argv[1:4])
try:
    path = next(line[3:] for line in Path("/proc/self/cgroup").read_text().splitlines() if line.startswith("0::"))
    group = Path("/sys/fs/cgroup") / path.lstrip("/")
    quota, period = map(int, (group / "cpu.max").read_text().split())
    bounded = (0 < quota <= cpus * period
               and int((group / "memory.max").read_text()) <= memory
               and int((group / "memory.swap.max").read_text()) == 0
               and int((group / "pids.max").read_text()) <= pids)
except (OSError, ValueError, StopIteration):
    bounded = False
if not bounded:
    sys.exit("L1 bwrap scope has missing or ineffective resource limits")
os.execvp(sys.argv[4], sys.argv[4:])
"""


def _scope_command(memory, cpus, pids_limit):
    unit = 1024 ** 3 if memory[-1].lower() == "g" else 1024 ** 2
    return ("systemd-run", "--user", "--quiet", "--scope", "-p", f"MemoryMax={memory.upper()}",
            "-p", "MemorySwapMax=0", "-p", f"TasksMax={pids_limit}", "-p", f"CPUQuota={cpus * 100}%",
            sys.executable, "-I", "-S", "-c", _SCOPE_EXEC, str(int(memory[:-1]) * unit), str(pids_limit), str(cpus))


def _bwrap_mount(path):
    home = Path.home().resolve()
    secret_dirs = (home / ".config", home / ".ssh")
    private_dirs = (*secret_dirs, home / ".elan/toolchains")
    if (home.is_relative_to(path)
            or any(directory.resolve().is_relative_to(path) for directory in private_dirs)
            or any(path.is_relative_to(directory.resolve()) for directory in secret_dirs)):
        raise ValueError(f"refusing broad or private L1 sandbox mount: {path}")
    return ["--ro-bind", str(path), str(path)]


def build_l1_bwrap_command(source_path, *, lean_bin, project_dir, memory, pids_limit, cpus=2,
                           timeout=None, kill_after=5, use_systemd_scope=True, lake_args=None,
                           lean_options=None, overlays=(), overlay_build=None, writable=()):
    env = build_lean_env(lean_bin, temp_home="/tmp")
    command = list(_scope_command(memory, cpus, pids_limit)) if use_systemd_scope else []
    command += _bwrap_rootfs()
    lake = find_lake_in_dir(lean_bin) or shutil.which("lake", path=env["PATH"])
    if lake:
        # Invoke the physical binary so linked elan toolchains need no parent or sibling mounts.
        lake = Path(lake).resolve()
        if not any(lake.is_relative_to(path) for path in _BWRAP_RUNTIME):
            prefix = lake.parent.parent
            if lake.parent.name == "bin" and (prefix / "lib/lean").is_dir():
                command += _bwrap_mount(prefix)
            else:
                command += _bwrap_mount(lake)
            env = build_lean_env(lake.parent, temp_home="/tmp")
    if project_dir:
        command += _bwrap_mount(Path(project_dir).resolve())
    options = list(lean_options or [f"--threads={cpus}", *LEAN_OPTIONS])
    if "-j" in options:
        j_idx = options.index("-j")
        if j_idx + 1 < len(options):
            env["LEAN_NUM_THREADS"] = options[j_idx + 1]
    if overlay_build is not None or (source_path is not None and overlays):
        mounts, lean = _bwrap_overlay_command(source_path, overlays, overlay_build, lean_options=options)
        command += mounts
    else:
        if source_path is not None:
            command += ["--ro-bind", str(Path(source_path).resolve()), "/tmp/proof.lean"]
        else:
            # The certificate shell payload uses these same absolute paths
            # in LEAN_PATH. Only the export scratch tree is writable.
            for path in overlays:
                command += _bwrap_mount(Path(path).resolve())
        lean = list(lake_args or ("lean", *options, "/tmp/proof.lean"))
    # Writable scratch trees (the certificate export work root) must be bound
    # before ``--remount-ro /``: bwrap creates the mount point on the still
    # writable tmpfs, and a later bind stays writable while the rest of the root
    # becomes read-only.
    for directory in writable:
        target = str(Path(directory).resolve())
        command += ["--bind", target, target]
    for name, value in env.items():
        command += ["--setenv", name, value]
    command += ["--remount-ro", "/", "--chdir", str(Path(project_dir).resolve()) if project_dir else "/tmp"]
    inner = [str(lake or "lake"), "env", *lean]
    if timeout is not None:
        timeout_bin = shutil.which("timeout", path=env["PATH"]) or "timeout"
        inner = [timeout_bin, f"--kill-after={kill_after}", str(timeout), *inner]
    return [*command, *inner]


def _l2_remaining(deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("L2 preflight time budget exhausted")
    return remaining


def run_toolkit_guards(source_path, *, module, rel_path, community_imports=(),
                       toolkit_dir=None, goldbach_repo=None, timeout=120):
    toolkit_dir = toolkit_dir or os.getenv("PROOFMESH_TOOLKIT_DIR")
    goldbach_repo = goldbach_repo or os.getenv("PROOFMESH_GOLDBACH_REPO")
    if not toolkit_dir or not goldbach_repo:
        return
    script = Path(toolkit_dir, "scripts", "check_guards.py")
    cmd = [sys.executable, str(script), str(source_path), "--repo", str(goldbach_repo),
           "--module", module, "--rel-path", rel_path, "--community-imports", ",".join(community_imports)]
    if _worker_lease.get() is None:
        return subprocess.run(cmd, env=build_lean_env(include_extra=True), capture_output=True,
                              text=True, timeout=timeout, check=True)
    with tempfile.TemporaryFile() as output:
        code, _ = run_compiler(cmd, output=output, cwd=None, local=False, timeout=timeout)
        output.seek(0)
        result = subprocess.CompletedProcess(cmd, code, output.read(4096).decode(errors="replace"))
        result.check_returncode()
        return result


class _WindowsCompilerJob:
    """Own a kill-on-close job; the gated launcher cannot spawn before assignment."""

    def __init__(self):
        import ctypes
        from ctypes import wintypes

        class BasicLimits(ctypes.Structure):
            _fields_ = [("PerProcessUserTimeLimit", ctypes.c_longlong),
                        ("PerJobUserTimeLimit", ctypes.c_longlong),
                        ("LimitFlags", wintypes.DWORD),
                        ("MinimumWorkingSetSize", ctypes.c_size_t),
                        ("MaximumWorkingSetSize", ctypes.c_size_t),
                        ("ActiveProcessLimit", wintypes.DWORD),
                        ("Affinity", ctypes.c_size_t),
                        ("PriorityClass", wintypes.DWORD),
                        ("SchedulingClass", wintypes.DWORD)]

        class ExtendedLimits(ctypes.Structure):
            _fields_ = [("BasicLimitInformation", BasicLimits),
                        ("IoInfo", ctypes.c_ulonglong * 6),
                        ("ProcessMemoryLimit", ctypes.c_size_t),
                        ("JobMemoryLimit", ctypes.c_size_t),
                        ("PeakProcessMemoryUsed", ctypes.c_size_t),
                        ("PeakJobMemoryUsed", ctypes.c_size_t)]

        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.CreateJobObjectW.argtypes = (wintypes.LPVOID, wintypes.LPCWSTR)
        kernel.CreateJobObjectW.restype = wintypes.HANDLE
        kernel.SetInformationJobObject.argtypes = (wintypes.HANDLE, ctypes.c_int,
                                                    wintypes.LPVOID, wintypes.DWORD)
        kernel.SetInformationJobObject.restype = wintypes.BOOL
        kernel.AssignProcessToJobObject.argtypes = (wintypes.HANDLE, wintypes.HANDLE)
        kernel.AssignProcessToJobObject.restype = wintypes.BOOL
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        kernel.CloseHandle.restype = wintypes.BOOL
        self.kernel = kernel
        self.handle = kernel.CreateJobObjectW(None, None)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        limits = ExtendedLimits()
        limits.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if not kernel.SetInformationJobObject(self.handle, 9, ctypes.byref(limits), ctypes.sizeof(limits)):
            error = ctypes.WinError(ctypes.get_last_error())
            self.close()
            raise error

    def attach(self, process):
        import ctypes
        if not self.kernel.AssignProcessToJobObject(self.handle, int(process._handle)):
            raise ctypes.WinError(ctypes.get_last_error())

    def close(self):
        if self.handle:
            import ctypes
            if not self.kernel.CloseHandle(self.handle):
                raise ctypes.WinError(ctypes.get_last_error())
            self.handle = None


# The Windows gate is a trusted stdlib-only launcher. It waits until assigned
# to the job before spawning Lake; no PID lookup or post-spawn assignment race.
_WINDOWS_COMPILER_GATE = (
    "import subprocess, sys; "
    "sys.exit(subprocess.call(sys.argv[1:], stdin=subprocess.DEVNULL) "
    "if sys.stdin.buffer.read(1) == b'1' else 125)"
)


def _terminate_compiler_tree(process, job):
    if job is not None:
        job.close()
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            # The group holds no signalable member left. Linux reports ESRCH
            # and macOS reports EPERM for that same empty group, so both mean
            # "nothing left to kill". We created the group ourselves
            # (start_new_session), so a refusal cannot mean "not ours".
            pass


def _posix_exit_observer(pid):
    """Observe exit without reaping the child; its PID still belongs to us.

    Linux and other waitid platforms use WNOWAIT. BSD/macOS Python builds
    without waitid can observe the same event via kqueue.
    """
    if all(hasattr(os, name) for name in ("waitid", "P_PID", "WEXITED", "WNOWAIT")):
        def exited():
            result = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            return result is not None and result.si_pid == pid

        return exited, lambda: None

    import select
    if not hasattr(select, "kqueue"):
        raise OSError("safe compiler process-group cleanup requires waitid(WNOWAIT) or kqueue")
    queue = select.kqueue()
    try:
        event = select.kevent(pid, filter=select.KQ_FILTER_PROC,
                              flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                              fflags=select.KQ_NOTE_EXIT)
        try:
            queue.control([event], 0, 0)
        except ProcessLookupError:
            # The child already exited; we have not reaped it.
            return lambda: True, queue.close
        return lambda: bool(queue.control(None, 1, 0)), queue.close
    except BaseException:
        queue.close()
        raise


def _available_pipe_reader(pipe):
    """Return a nonblocking reader: None means no bytes yet, b'' means EOF.

    Windows Python 3.11 cannot set anonymous pipes nonblocking. Peek first,
    then read only the bytes available, without a competing reader thread.
    """
    fd = pipe.fileno()
    if os.name == "nt":
        import ctypes
        import msvcrt
        from ctypes import wintypes

        peek = ctypes.WinDLL("kernel32", use_last_error=True).PeekNamedPipe
        peek.argtypes = (wintypes.HANDLE, wintypes.LPVOID, wintypes.DWORD,
                         ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(wintypes.DWORD),
                         ctypes.POINTER(wintypes.DWORD))
        peek.restype = wintypes.BOOL
        handle = msvcrt.get_osfhandle(fd)

        def read():
            available = wintypes.DWORD()
            if not peek(handle, None, 0, None, ctypes.byref(available), None):
                error = ctypes.get_last_error()
                if error in (109, 232, 233):  # broken/closing/disconnected pipe
                    return b""
                raise ctypes.WinError(error)
            return os.read(fd, min(65536, available.value)) if available.value else None
    else:
        os.set_blocking(fd, False)

        def read():
            try:
                return os.read(fd, 65536)
            except BlockingIOError:
                return None
    return read


def _run_with_log_limit(cmd, **options):
    """Do not consume an artifact when the compiler log was incomplete."""
    truncated = False

    def mark_truncated():
        nonlocal truncated
        truncated = True

    result = run_compiler(cmd, max_output_bytes=MAX_COMPILER_LOG_BYTES,
                          on_truncate=mark_truncated, **options)
    if truncated:
        raise OSError(COMPILER_OUTPUT_LIMIT)
    return result


def run_compiler(cmd, *, output, cwd, timeout, local, lean_bin=None, temp_home=None, include_git=False,
                 lean_path=(), threads=None, on_invoke=None, max_output_bytes=None, on_truncate=None, deadline=None):
    env = build_lean_env(lean_bin, temp_home=temp_home, include_git=include_git)
    if threads is not None:
        # Lake initializes its own Lean runtime before forwarding -j to Lean.
        env["LEAN_NUM_THREADS"] = str(threads)
    if lean_path:
        # Local overlay injection: prepend the private artifact directories so Lean
        # resolves them before the project's own libraries, without writing to the root.
        inherited = env.get("LEAN_PATH")
        env["LEAN_PATH"] = os.pathsep.join([*map(str, lean_path), *([inherited] if inherited else [])])
    lease = _worker_lease.get()
    if lease is not None:
        cancelled, lease_deadline = lease
        if cancelled.is_set():
            raise VerificationCancelled("verification lease revoked")
        if lease_deadline is not None:
            deadline = lease_deadline if deadline is None else min(deadline, lease_deadline)

    # Probes can propagate TimeoutExpired before any receipt is built. Never
    # attach paths or the sandbox argv, even when the lease is already over.
    def check_deadline(limit):
        if limit is not None and time.monotonic() >= limit:
            raise subprocess.TimeoutExpired("compiler", timeout)

    check_deadline(deadline)
    if Path(cmd[0]).name == "systemd-run":
        env = _scope_env(env)
    if os.name == "nt":
        executable = shutil.which(cmd[0], path=env["PATH"])
        if not executable:
            raise FileNotFoundError(f"missing verifier executable: {cmd[0]}")
        cmd = [executable, *cmd[1:]]
    options = dict(cwd=cwd, env=env, stdout=subprocess.PIPE if max_output_bytes is not None else output,
                   stderr=subprocess.STDOUT)
    use_wait4 = bool(local and hasattr(os, "wait4"))
    if os.name != "nt":
        options["start_new_session"] = True
    if max_output_bytes is not None:
        options["bufsize"] = 0

    written = 0

    def keep_chunk(chunk):
        nonlocal written
        keep = chunk[:max(0, max_output_bytes - written)]
        if keep:
            output.write(keep)
            written += len(keep)
        if len(keep) < len(chunk) and on_truncate is not None:
            on_truncate()

    job = _WindowsCompilerJob() if os.name == "nt" else None
    try:
        launch = cmd
        if job is not None:
            launch = [sys.executable, "-I", "-S", "-c", _WINDOWS_COMPILER_GATE, *cmd]
            options["stdin"] = subprocess.PIPE
        check_deadline(deadline)
        process = subprocess.Popen(launch, **options)
    except BaseException:
        if job is not None:
            job.close()
        raise
    with process:
        reader = None
        peak = None
        close_observer = None
        owns_pid = True
        tree_cleaned = False

        def clean_tree():
            nonlocal tree_cleaned
            if not tree_cleaned:
                # Never signal a process group after reaping its leader.
                if job is not None or (owns_pid and process.returncode is None):
                    _terminate_compiler_tree(process, job)
                tree_cleaned = True

        def reap():
            nonlocal peak
            if process.returncode is not None or not owns_pid:
                return
            if use_wait4:
                _, status, usage = os.wait4(process.pid, 0)
                process.returncode = os.waitstatus_to_exitcode(status)
                divisor = 1024 ** 2 if sys.platform == "darwin" else 1024
                peak = round(usage.ru_maxrss / divisor, 2)
            else:
                process.wait()

        def drain_remaining():
            # No blocking reads: a descendant may have escaped the group or
            # retained the pipe. Incomplete diagnostics cannot certify a pass.
            nonlocal reader
            drain_deadline = time.monotonic() + 1
            while reader is not None and time.monotonic() < drain_deadline:
                chunk = reader()
                if chunk == b"":
                    reader = None
                elif chunk:
                    keep_chunk(chunk)
                else:
                    time.sleep(0.01)
            if reader is not None and on_truncate is not None:
                on_truncate()

        try:
            if job is not None:
                try:
                    job.attach(process)
                    process.stdin.write(b"1")
                    process.stdin.close()
                except BaseException:
                    # Fail closed: never release an uncontained compiler.
                    if process.poll() is None:
                        process.kill()
                    raise
            if on_invoke is not None:
                on_invoke(cmd)
            if job is None:
                exited, close_observer = _posix_exit_observer(process.pid)
            process_deadline = time.monotonic() + timeout
            if deadline is not None:
                process_deadline = min(process_deadline, deadline)
            if max_output_bytes is not None:
                reader = _available_pipe_reader(process.stdout)
            while True:
                if lease is not None and cancelled.is_set():
                    raise VerificationCancelled("verification lease revoked")
                # Poll the pipe and process together. An inherited stdout handle
                # cannot block shutdown or race a subsequent diagnostic read.
                chunk = reader() if reader is not None else None
                if chunk == b"":
                    reader = None
                elif chunk:
                    keep_chunk(chunk)
                try:
                    finished = process.poll() is not None if job is not None else exited()
                except ChildProcessError:
                    # Another reaper took ownership; the PID is no longer safe
                    # to signal. Propagate the error, never guess its status.
                    owns_pid = False
                    raise
                if finished:
                    # POSIX: leave the leader unreaped until group cleanup.
                    # Windows: the Job Object holds a kernel handle, not a PID.
                    clean_tree()
                    reap()
                    drain_remaining()
                    return process.returncode, peak
                check_deadline(process_deadline)
                if not chunk:
                    time.sleep(0.02)
        except BaseException:
            clean_tree()
            reap()
            drain_remaining()
            raise
        finally:
            if close_observer is not None:
                close_observer()
            if job is not None:
                job.close()


class Verifier(VerificationChecks):
    mode = "local"

    def __init__(self, backend=None, project_dir=None, l2_image=None, max_concurrency=None,
                 l1_timeout=None, l2_timeout=None, lean_bin=None, goldbach_repo=None, toolkit_dir=None, *,
                 tier=None, l1_sandbox=None, l1_image=None, l1_memory_limit=None, l2_memory_limit=None,
                 l1_pids_limit=256, l1_cpus=2, l2_cpus=L2_CPUS,
                 unsafe_host_l1=False, require_l1_sandbox=False, allow_unsafe_host_env=True, compile_lock_path=None):
        self.l1_timeout = configured_timeout(l1_timeout, "l1_timeout", 180)
        self.l2_timeout = configured_timeout(l2_timeout, "l2_timeout", 930)
        if max_concurrency is None:
            max_concurrency = int(os.getenv("PROOFMESH_MAX_CONCURRENT_CHECKS", "2"))
        if type(max_concurrency) is not int or max_concurrency < 1:
            raise ValueError("max_concurrency must be a positive integer")
        self._compile_slots = Capacity(max_concurrency)
        self.workspace_lock = WorkspaceLock()
        self.lean_bin = lean_bin or os.getenv("PROOFMESH_LEAN_BIN")
        self.goldbach_repo = goldbach_repo
        self.toolkit_dir = toolkit_dir
        self.l1_sandbox = l1_sandbox or os.getenv("PROOFMESH_L1_SANDBOX", "auto")
        # Deprecated image metadata. Sibling containers are gone, so neither value
        # affects execution; they only remain readable for older callers that still
        # register an image name. ``tier`` is the authoritative capability selector.
        self.l1_image = l1_image or os.getenv("PROOFMESH_L1_IMAGE")
        self.l2_image = l2_image or os.getenv("PROOFMESH_L2_IMAGE")
        # The tier is an explicit capability selector. ``l2_image`` is inert
        # metadata for older callers: a Worker that runs inside the image never
        # needs it to decide which jobs it may take.
        self.tier = tier or os.getenv("PROOFMESH_IMAGE_TIER") or "basic"
        if self.tier not in ("basic", "heavy"):
            raise ValueError("verifier tier must be basic or heavy")
        if self.lean_bin and backend != "mock" and not find_lake_in_dir(self.lean_bin):
            raise ValueError("lean_bin must contain an executable lake")
        if not backend and not (self.lean_bin or shutil.which("lake")):
            raise ValueError("no Lean toolchain found (lake or lean_bin/PROOFMESH_LEAN_BIN); "
                             "for the compile-free demo backend pass "
                             "--verifier-backend mock or Verifier(\"mock\")")
        self.backend = backend or "lean"
        self.compile_lock = CompileLock(enabled=self.backend == "lean", path=compile_lock_path)
        if self.backend not in {"lean", "mock"}:
            raise ValueError("backend must be lean or mock")
        if self.backend == "mock":
            logging.getLogger(__name__).warning(
                "MOCK BACKEND enabled: static checks only, no Lean compilation and no axiom audit")
        self.project_dir = project_dir or os.getenv("PROOFMESH_LEAN_PROJECT")
        self.l1_memory_limit = l1_memory_limit if l1_memory_limit is not None else os.getenv("PROOFMESH_L1_MEMORY_LIMIT", "8g")
        if not re.fullmatch(r"[0-9]+[gGmM]", self.l1_memory_limit) or not self.l1_memory_limit[:-1].strip("0"):
            raise ValueError("l1_memory_limit must be a positive size such as 8g or 512m")
        self.l2_memory_limit = (l2_memory_limit if l2_memory_limit is not None
                                else os.getenv("PROOFMESH_L2_MEMORY_LIMIT", L2_MEMORY_LIMIT))
        if not re.fullmatch(r"[0-9]+[gGmM]", self.l2_memory_limit) or not self.l2_memory_limit[:-1].strip("0"):
            raise ValueError("l2_memory_limit must be a positive size such as 12g or 4096m")
        self.l1_pids_limit = configured_timeout(l1_pids_limit, "l1_pids_limit", 256)
        self.l1_cpus = configured_timeout(l1_cpus, "l1_cpus", 2)
        self.l2_cpus = configured_timeout(l2_cpus, "l2_cpus", L2_CPUS)
        # PROOFMESH_UNSAFE_HOST_L1 stays available for direct single-operator construction such as a
        # test fixture. The entry points that compile untrusted member source (the Host and the
        # worker) pass allow_unsafe_host_env=False, so a leftover variable cannot drop a sandbox
        # requirement there.
        self.unsafe_host_l1 = unsafe_host_l1 or (allow_unsafe_host_env
                                                 and os.getenv("PROOFMESH_UNSAFE_HOST_L1") == "1")
        self.require_l1_sandbox = require_l1_sandbox
        self.use_systemd_scope = True
        self.active_sandbox = self.resolve_compile_sandbox() if self.backend == "lean" else "none"
        if self.unsafe_host_l1:
            logging.getLogger(__name__).warning(
                "UNSAFE HOST L1 enabled: Lean may execute directly on the verifier host")

    @property
    def max_concurrency(self):
        return self._compile_slots.limit

    @max_concurrency.setter
    def max_concurrency(self, value):
        self._compile_slots.resize(value)

    def resolve_compile_sandbox(self):
        """Pick the optional bare-metal compile sandbox. The container is the sandbox.

        Docker is intentionally absent: a Worker already runs inside the verifier
        image and never spawns sibling containers for L1 or L2.
        """
        mode = self.l1_sandbox
        if mode == "docker":
            raise ValueError("l1_sandbox=docker was removed; the Worker itself is the sandbox")
        if mode not in ("bwrap", "auto", "none"):
            raise ValueError("unknown L1 sandbox mode")
        path = build_lean_env(self.lean_bin)["PATH"]
        bwrap = sys.platform.startswith("linux") and shutil.which("bwrap", path=path)
        if mode in ("bwrap", "auto") and bwrap and _probe((*_bwrap_rootfs(bwrap), "--chdir", "/", "/bin/true")):
            scope = _scope_command(self.l1_memory_limit, self.l1_cpus, self.l1_pids_limit)
            self.use_systemd_scope = _probe((*scope, "/bin/true"), systemd=True)
            if not self.use_systemd_scope and not self.unsafe_host_l1:
                raise ValueError("L1 bwrap requires systemd-run --user --scope with memory, PID and CPU limits")
            return "bwrap"
        if mode == "bwrap":
            raise ValueError("L1 bwrap requires Linux and a working bwrap executable")
        if (self.require_l1_sandbox or mode == "none") and not self.unsafe_host_l1:
            raise ValueError("unsandboxed L1 requires --sandbox-external")
        return "none"

    def supports_l1_overlays(self):
        # In-process execution injects the overlay cache through LEAN_PATH, so no
        # sandbox-specific mount is needed.
        return True

    def compilation_image(self, image):
        """Deprecated: no derived sibling images exist any more."""
        return image

    def slot_limits(self, l2=False):
        """Per-slot hard cap and the ``-M``/``-j`` budget the compiler receives."""
        hard_memory = self.l2_memory_limit if l2 else self.l1_memory_limit
        hard_cpus = self.l2_cpus if l2 else self.l1_cpus
        return dict(memory=hard_memory, cpus=hard_cpus, memory_mb=slot_memory_mb(hard_memory),
                    threads=self.slot_threads())

    def slot_threads(self):
        """Lean threads for one compile: share the container cores across slots.

        Every slot used to take the whole container core count, so ``-j`` was
        multiplied by the concurrency limit (2 slots x 24 cores = 48 threads on a
        24-core container).  Lean's own parallelism is now divided by the number of
        slots this Worker may run, never below one.
        """
        return max(1, cgroup_v2_cores() // self._compile_slots.limit)

    def _lean_options(self, l2=False, *, limits=None):
        limits = limits or self.slot_limits(l2)
        return ["-M", str(limits["memory_mb"]), "-j", str(limits["threads"]), *LEAN_OPTIONS]

    @contextmanager
    def workspace_reader(self):
        # run_once already holds the host compile lock when it dispatches a job.
        # Take it first here too, then the workspace lock, then a capacity slot
        # only around actual compilation. Both outer locks permit nested reads.
        with self.compile_lock.slot(), self.workspace_lock.read():
            yield

    def certificate_export(self, payload, *, root, log, timeout=None, overlays=()):
        """Run a Goldbach certificate pipeline inside this Worker's compile domain.

        Certificate export used to call ``run_compiler`` directly: it bypassed the
        L1 sandbox, never took ``compile_lock``/``_compile_slots`` and invoked Lean
        without ``-M``/``-j``, so admission evidence was produced somewhere the
        production compiles never run.  It now shares the lock, the slot budget,
        the Lean options and -- under bwrap -- the same read-only root.  The
        export work tree ``root`` is bound writable inside that root; ``log``
        receives the compiler output.  Returns the process exit code.
        """
        limits = self.slot_limits(l2=True)
        # ``-M``/``-j`` come from the shared slot budget; the payload script forwards
        # its extra arguments to every ``lean`` invocation it makes.
        argv = [*payload, *self._lean_options(l2=True)]
        outer_timeout = self.l2_timeout if timeout is None else timeout
        with self.workspace_reader(), self._compile_slots:
            if self.active_sandbox == "bwrap":
                inner_timeout, kill_after, outer_timeout = _sandbox_timeouts(outer_timeout)
                command = build_l1_bwrap_command(
                    None, lean_bin=self.lean_bin, project_dir=self.project_dir,
                    memory=limits["memory"], pids_limit=self.l1_pids_limit, cpus=limits["cpus"],
                    timeout=inner_timeout, kill_after=kill_after, use_systemd_scope=self.use_systemd_scope,
                    lake_args=argv, overlays=overlays, writable=(root,))
            else:
                # In-place deployment: the container is the sandbox, and the browser
                # of the export runs exactly like an L1 compile would.
                command = ["lake", "env", *argv]
            code, _ = _run_with_log_limit(command, output=log, cwd=self.project_dir, timeout=outer_timeout,
                                        local=True, lean_bin=self.lean_bin)
        return code

    def build_module(self, module, image, baseline):
        """Build the requested olean in the pinned local project and return its inventory.

        ``image`` is accepted for callers that still pass the deprecated sibling-image
        name; the build itself runs in this process against the local project.
        """
        from .verifier_inventory import local_inventory
        from .verifier_modules import MODULE_NAME

        if not isinstance(module, str) or not MODULE_NAME.fullmatch(module):
            raise ValueError("invalid module name")
        verify_toolchain_baseline(self, baseline)
        started = time.monotonic()
        with self.compile_lock.slot(), self.workspace_lock.write(), self._compile_slots:
            command = ["lake", "build", f"+{module}:olean"]
            with tempfile.TemporaryFile() as log:
                code, _ = _run_with_log_limit(command, output=log, cwd=self.project_dir,
                                              timeout=self.l2_timeout, local=True, lean_bin=self.lean_bin)
                if code:
                    log.seek(0)
                    err_text = log.read(2048).decode(errors="replace") or "module build failed"
                    if is_checkpoint_enabled():
                        emit_checkpoint(
                            service="pm-worker",
                            layer="verifier",
                            flow="verifier_queue",
                            stage="worker.slot.compile",
                            outcome="error",
                            elapsed_ms=(time.monotonic() - started) * 1000.0,
                            error_code=f"build_exit_{code}",
                            detail={"op": "build_module", "module": module, "exit_code": code},
                        )
                    raise ValueError(err_text)
            inventory = local_inventory(self)
            if module not in inventory["modules"]:
                raise ValueError("local project does not contain the requested module")
            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="pm-worker",
                    layer="verifier",
                    flow="verifier_queue",
                    stage="worker.slot.compile",
                    outcome="ok",
                    elapsed_ms=(time.monotonic() - started) * 1000.0,
                    detail={"op": "build_module", "module": module, "exit_code": 0},
                )
            return inventory

    def _check(self, source, signature, allow_sorry, target_module, allowed_imports, l2, audit_target=None):
        start = time.monotonic()
        # ``backend`` keeps the historical L1/L2 lane label the Host already stores.
        # It no longer means a sibling Docker container was involved.
        backend = "docker" if l2 else self.backend
        audit_target, target_errors = resolve_audit_target(
            source, signature, backend=backend, l2=l2, allow_sorry=allow_sorry,
            target_module=target_module, audit_target=audit_target)
        source, guard, errors = prepare_source(source, signature, allow_sorry, target_module, allowed_imports,
                                              l2, audit_target)
        errors.extend(target_errors)
        static_rejection = bool(errors)
        compiled = False
        compile_evidence = {}
        usage = None
        memory = None
        limits = self.slot_limits(l2)
        resource_limits = {"timeout_seconds": self.l2_timeout if l2 else self.l1_timeout,
                           "memory": limits["memory"], "slot_memory_mb": limits["memory_mb"],
                           "threads": limits["threads"]}
        if not errors:
            if backend == "mock":
                # A deterministic transport fixture. Recognize the demo's explicit failure.
                if re.search(r"^\s*(?:by\s+)?fail\b", source, re.M):
                    errors.append("mock: explicit failing tactic")
            else:
                def run_compile(*args, **kwargs):
                    token = _compile_evidence.set(compile_evidence)
                    try:
                        end = kwargs.get("deadline") or time.monotonic() + resource_limits["timeout_seconds"]
                        result = self._compile(*args, **kwargs)
                        errors, checked, _ = result
                        # Only retry an unchecked runtime failure. Never match a
                        # phrase embedded in an ordinary source diagnostic.
                        if (checked or limits["threads"] <= 1 or len(errors) != 1
                                or not re.fullmatch(
                                    r"(?:libc[+][+]abi: terminating due to uncaught exception of type )?"
                                    r"(?:lean::exception:\s*)?failed to create thread: Resource temporarily unavailable",
                                    errors[0].strip()) or time.monotonic() >= end):
                            return result
                        resource_limits.update(_thread_failure_limits())
                        resource_limits.update(initial_threads=limits["threads"], threads=1)
                        kwargs.update(deadline=end, single_thread=True)
                        return self._compile(*args, **kwargs)
                    finally:
                        _compile_evidence.reset(token)

                try:
                    with self.workspace_reader(), self._compile_slots, capture_resource_evidence() as cgroup_evidence:
                        memory = sample_memory()
                        deadline = start + self.l2_timeout if l2 else None
                        if l2 and target_module:
                            with tempfile.TemporaryDirectory() as tmp:
                                path = Path(tmp, "Proof.lean")
                                path.write_bytes(source.encode("utf-8"))
                                run_toolkit_guards(path, module=target_module, toolkit_dir=self.toolkit_dir,
                                                   timeout=min(120, _l2_remaining(deadline)),
                                                   goldbach_repo=self.goldbach_repo,
                                                   rel_path="lean/" + target_module.replace(".", "/") + ".lean",
                                                   community_imports=sorted(m for m in allowed_imports or ()
                                                                            if m.startswith("Conjectures.")))
                        if l2:
                            errors, compiled, usage = run_compile(source, True, False, audit_target,
                                                                  deadline=deadline)
                        elif audit_target:
                            errors, compiled, usage = run_compile(source, l2, False, audit_target)
                        else:
                            errors, compiled, usage = run_compile(source, l2, allow_sorry)
                        resource_limits.update(cgroup_evidence)
                except (OSError, subprocess.SubprocessError) as exc:
                    errors.append(verification_process_error(exc))
        fact = ""
        if compiled:
            fact = ("Lean rejected the generated source" if errors else
                    "Lean elaborated a draft with placeholders permitted" if allow_sorry else
                    "Lean compiled the frozen theorem")
        timings = asdict(usage or _CompileUsage())
        oom = timings.pop("cgroup_oom_kill")
        if oom is not None:
            resource_limits["compile_cgroup_oom_kill"] = oom
        if memory is not None:
            resource_limits["memory_pressure"] = memory.evidence(sample_memory())
        duration_ms = round((time.monotonic() - start) * 1000)
        res = VerifyResult(not errors, guard.ok, errors, " ".join(" ".join(errors).split())[:300],
                           fact, duration_ms, backend=backend, compiler_checked=compiled,
                           diagnostic="\n".join(errors)[:4096], **timings,
                           resource_limits=resource_limits,
                           execution_class="LEAN_DIAG" if static_rejection or compile_evidence.get("missing_import_root_built") else None)
        if is_checkpoint_enabled():
            cp_flags = []
            if (oom or 0) > 0 or reported_out_of_memory(res.diagnostic):
                cp_flags.append("cgroup_oom_detected")
            if any("Lean overlays require a local compiler environment" in err for err in errors):
                cp_flags.append("bwrap_overlay_missing")
            emit_checkpoint(
                service="pm-worker",
                layer="verifier",
                flow="verifier_queue",
                stage="worker.slot.compile",
                outcome="ok" if res.ok else "error",
                elapsed_ms=duration_ms,
                error_code=res.execution_class if not res.ok else None,
                anomaly_flags=cp_flags,
                detail={
                    "op": "check",
                    "backend": backend,
                    "l2": bool(l2),
                    "sandbox": self.active_sandbox,
                    "compiler_checked": bool(compiled),
                    "guard_ok": bool(guard.ok),
                    "peak_rss_mb": timings.get("peak_rss_mb"),
                    "lean_compile_ms": timings.get("lean_compile_ms"),
                    "oom_kill_delta": oom,
                },
            )
        return res

    def verify_module(self, source, *, declarations, allowed_imports, trusted_suffix="",
                      certificates=(), max_heartbeats=400000, reviewed_source=False):
        """Compile a standalone module with full diagnostics and per-declaration audits.

        The evaluator alone may supply a trusted suffix or a byte-verified reference
        with embedded audits. Candidate source always passes the source guard.
        """
        declarations = tuple(declarations)
        targets = declarations + tuple(certificates)
        if not declarations or len(set(targets)) != len(targets) or any(
                not re.fullmatch(DECLARATION_NAME, name) for name in targets):
            raise ValueError("expected distinct audit declaration names")
        guard = check_lean_source(source, allowed_imports=set(allowed_imports), forbid_global_simp=True)
        if not reviewed_source:
            issues = [*guard.errors]
            issues.extend(f"benchmark import is not allowed: {name}"
                          for name in guard.imports if name not in allowed_imports)
            visible = visible_source(source)
            reserved = rf"\b(?:export|{BENCHMARK_SCOPE}|{BENCHMARK_CONTRACT})\b"
            if visible is None or re.search(reserved, visible):
                issues.append("candidate must preserve the contract scope and instance environment")
            # Local instances disappear with the enclosing evaluator section.
            # Reuse the shared fragment policy to reject global instances,
            # exports and unbalanced blocks before that section is generated.
            issues.extend(check_scoped_fragment(source))
            if issues:
                return dict(status="GUARD_REJECTED", errors=issues, diagnostic="", axioms={},
                            compiler_checked=False, compiler_invoked=False, launcher_invoked=False)
        if self.backend != "lean":
            return dict(status="NOT_RUN", errors=[], diagnostic="", axioms={},
                        compiler_checked=False, compiler_invoked=False, launcher_invoked=False)
        start = time.monotonic()
        observed = {"compiler_invoked": False, "launcher_invoked": False}
        if not reviewed_source:
            source, layout = self._candidate_layout(source, declarations, trusted_suffix)
        else:
            # Preserve the reference bytes as a prefix, including its embedded
            # audits, but always elaborate the evaluator's current contract.
            source = self._reference_source(source, trusted_suffix)
        with self.workspace_reader(), self._compile_slots:
            errors, checked, usage = self._compile(
                source, False, False, audit_targets=targets, observed=observed, max_heartbeats=max_heartbeats,
                embedded_audit=declarations if reviewed_source else (),
            )
        if (not reviewed_source and observed["status"] == "COMPILE_FAILED"
                and not observed.get("diagnostic_truncated")):
            status = self._classify_candidate_failure(
                observed["diagnostic"], observed["requested_command"][-1], layout,
                observed["audit_command_lines"].values())
            observed["status"] = status
            if status == "CONTRACT_MISMATCH":
                observed["semantic_review"] = "REQUIRED_FOR_ALTERNATE_ENCODING"
        return dict(**observed, errors=errors, compiler_checked=checked, **asdict(usage or _CompileUsage()),
                    duration_ms=round((time.monotonic() - start) * 1000))

    @staticmethod
    def _reference_source(source, trusted_suffix):
        return source + f'\n#check "{LEAN_START_MARKER}"\n' + trusted_suffix

    @staticmethod
    def _candidate_layout(source, declarations, trusted_suffix):
        """Build the evaluator-owned source and its exact diagnostic boundaries."""
        visible = visible_source(source)
        if visible is None:
            raise ValueError("unbalanced comment in candidate source")
        header = re.match(r"(?:[^\S\r\n]*\r?\n|[ \t]*import[ \t]+[\w.]+[ \t]*(?:\r?\n|$))*", visible)
        # The masked header may end on a newline inside a block comment.
        # Split after the last visible import's module name, or before all
        # comments if there are no imports; both are real token boundaries.
        import_end = max((match.end() for match in re.finditer(
            r"(?m)^[ \t]*import[ \t]+[\w.]+", header.group())), default=0)
        imports, body = source[:import_end], source[import_end:]
        source = (f'{imports}\n#check "{LEAN_START_MARKER}"\n'
                  f"section {BENCHMARK_SCOPE}\n{body}\nend {BENCHMARK_SCOPE}\n")
        root_start = source.count("\n") + 1
        source += "".join(f"#check _root_.{name}\n" for name in declarations)
        contract_start = source.count("\n") + 1
        source += trusted_suffix
        contract_last = contract_start + len(trusted_suffix.splitlines()) - 1
        return source, (root_start, contract_start, contract_last)

    @staticmethod
    def _append_module_audits(source, targets, embedded=()):
        lines = {}
        for name in targets:
            if name not in embedded:
                lines[name] = source.count("\n") + 2
                source += f"\n#print axioms _root_.{name}\n"
        return source, lines

    @staticmethod
    def _classify_candidate_failure(diagnostic, source_path, layout, audit_lines):
        root_start, contract_start, contract_last = layout
        failures = Verifier._candidate_errors(diagnostic, source_path)
        audit_lines = set(audit_lines)
        root_error = any(root_start <= line < contract_start for line, _ in failures)
        # A missing root also breaks its appended audit. Only ignore the
        # evaluator's exact audit lines, never candidate/dependency errors.
        if root_error and all(root_start <= line <= contract_last or line in audit_lines
                              for line, _ in failures):
            return "ROOT_MISSING"
        if failures and all(contract_start <= line <= contract_last for line, _ in failures):
            if any(re.search(r"(?i)type mismatch", message) for _, message in failures):
                return "CONTRACT_MISMATCH"
            return "SEMANTIC_REVIEW_REQUIRED"
        return "COMPILE_FAILED"

    def check_environment(self, *, l2=False, image_id=None, imports=("Lean",), personal=False):
        """Compile one self-check probe here and report the resolved Lean version."""
        if not imports or any(not re.fullmatch(DECLARATION_NAME, item) for item in imports):
            raise ValueError("invalid verifier probe imports")
        # Module-mode imports avoid loading Mathlib's private declarations on
        # small participant machines. Do not rewrite members' actual submissions.
        personal = personal or os.environ.get("PROOFMESH_PARTICIPANT") == "1"
        source = "module\n" if personal else ""
        source += "".join(f"import {item}\n" for item in imports)
        if personal:
            source += "public "
        source += (
            'theorem proofMeshSelfcheck : 1 + 1 = 2 := by decide\n'
            '#eval IO.println ("ProofMeshSelfcheckLean:" ++ Lean.versionString)\n'
        )
        # Cold Mathlib imports can exceed the lightweight probe budget on any
        # Worker. _compile also enforces the configured L1/L2 deadline.
        mathlib = any(item == "Mathlib" or item.startswith("Mathlib.") for item in imports)
        timeout = 180 if mathlib else (60 if personal else 20)
        info = {}
        with self.workspace_reader(), self._compile_slots, lean_overlays((), image_id):
            errors, compiled, _ = self._compile(source, l2, False, "proofMeshSelfcheck", version_info=info,
                                                deadline=time.monotonic() + timeout)
        return errors, compiled, info.get("lean_version")

    def _compile(self, source, l2, allow_sorry, audit_target=None, *,
                 audit_targets=(), observed=None, max_heartbeats=None, embedded_audit=(), deadline=None,
                 version_info=None, single_thread=False):
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryFile() as output:
            path = Path(tmp, "Proof.lean")
            home_dir = Path(tmp, "home")
            home_dir.mkdir()
            audit_line = source.count("\n") + 2 if audit_target else None
            if audit_target:
                source += f"\n#print axioms {audit_target}\n"
            elif observed is None:
                source += f'\n#check "{LEAN_START_MARKER}"\n'
            source, audit_command_lines = self._append_module_audits(source, audit_targets, embedded_audit)
            if observed is not None:
                observed["audit_command_lines"] = audit_command_lines
            path.write_bytes(source.encode("utf-8"))
            overlays = tuple(_overlay_paths.get())
            if overlays and not self.supports_l1_overlays():
                return ["Lean overlays require a local compiler environment"], False, None
            outer_timeout = self.l2_timeout if l2 else self.l1_timeout
            if deadline is not None:
                outer_timeout = min(outer_timeout, _l2_remaining(deadline))
            limits = self.slot_limits(l2)
            if single_thread:
                limits["threads"] = 1
            lean_options = self._lean_options(l2, limits=limits)
            if self.active_sandbox == "bwrap":
                inner_timeout, kill_after, outer_timeout = _sandbox_timeouts(outer_timeout)
                cmd = build_l1_bwrap_command(path, lean_bin=self.lean_bin, project_dir=self.project_dir,
                                             memory=limits["memory"], pids_limit=self.l1_pids_limit,
                                             cpus=limits["cpus"], timeout=inner_timeout, kill_after=kill_after,
                                             use_systemd_scope=self.use_systemd_scope,
                                             lean_options=lean_options, overlays=overlays)
            else:
                # The Worker's own environment is the sandbox: run the pinned project
                # compiler in this process. Overlays reach Lean through the front of
                # LEAN_PATH, never through a write to the read-only project root.
                cmd = ["lake", "env", "lean", *lean_options, str(path)]
            if max_heartbeats is not None:
                cmd[cmd.index(LEAN_OPTIONS[0])] = f"-DmaxHeartbeats={max_heartbeats}"
            if observed is not None:
                observed.update(compiled_source_sha256=hashlib.sha256(path.read_bytes()).hexdigest(),
                                requested_command=cmd, cwd=str(self.project_dir), resources=dict(
                                    sandbox=self.active_sandbox, timeout_seconds=outer_timeout,
                                    max_heartbeats=max_heartbeats, auto_implicit=False,
                                    memory=limits["memory"], slot_memory_mb=limits["memory_mb"],
                                    threads=limits["threads"], pids=self.l1_pids_limit, cpus=limits["cpus"]))
            stream_truncated = False

            def _mark_truncated():
                nonlocal stream_truncated
                stream_truncated = True

            cgroup_before = cgroup_v2_memory()

            def cgroup_usage(usage):
                evidence = cgroup_memory_evidence(cgroup_before, cgroup_v2_memory())
                if evidence is None:
                    return usage
                sink = _resource_evidence.get()
                if sink is not None:
                    sink.update(evidence)
                if usage is not None and usage.cgroup_oom_kill is None and evidence.get("cgroup_oom_kill"):
                    usage.cgroup_oom_kill = evidence["cgroup_oom_kill"]
                return usage

            try:
                run_start = time.monotonic()
                code, peak = run_compiler(cmd, output=output, cwd=self.project_dir,
                                          timeout=outer_timeout, local=True, threads=limits["threads"],
                                          lean_bin=self.lean_bin, temp_home=home_dir, lean_path=overlays,
                                          **({"deadline": deadline} if deadline is not None else {}),
                                          max_output_bytes=(MAX_BENCHMARK_LOG_BYTES if observed is not None
                                                            else MAX_COMPILER_LOG_BYTES),
                                          on_truncate=_mark_truncated,
                                          **({"include_git": True, "on_invoke": lambda argv: observed.update(
                                              command=argv, launcher_invoked=True, compiler_invoked=None)}
                                             if observed is not None else {}))
                compile_ms = round((time.monotonic() - run_start) * 1000)
            except OSError as exc:
                if observed is None:
                    raise
                try:
                    diagnostic, truncated = self._read_bounded_output(output)
                except OSError:
                    diagnostic, truncated = "", True
                if observed["launcher_invoked"]:
                    errors, _, _ = self._module_result(
                        diagnostic, None, None, audit_targets, observed,
                        truncated=stream_truncated or truncated,
                    )
                    self._observe_lean_invocation(diagnostic, observed)
                    observed["status"] = "ERROR"
                    return [str(exc), *errors], False, None
                observed.update(status="ENV_BLOCKED", exit_code=None, diagnostic=diagnostic,
                                axioms={}, axiom_report_issues={})
                if stream_truncated or truncated:
                    observed["diagnostic_truncated"] = True
                return [str(exc)], False, None
            except subprocess.TimeoutExpired as exc:
                if observed is None:
                    raise
                diagnostic, truncated = self._read_bounded_output(output)
                errors, checked, usage = self._module_result(
                    diagnostic, None, None, audit_targets, observed,
                    timed_out=True, truncated=stream_truncated or truncated,
                )
                self._observe_lean_invocation(diagnostic, observed)
                return [str(exc), *errors], checked and observed["compiler_invoked"] is True, cgroup_usage(usage)
            usage = cgroup_usage(_CompileUsage(peak, lean_compile_ms=compile_ms))
            if observed is not None:
                diagnostic, truncated = self._read_bounded_output(output)
                errors, checked, usage = self._module_result(
                    diagnostic, code, usage, audit_targets, observed,
                    truncated=stream_truncated or truncated)
                self._observe_lean_invocation(diagnostic, observed)
                if observed["compiler_invoked"] is not True:
                    if observed["status"] not in {"TIMEOUT", "RESOURCE_LIMIT"}:
                        observed["status"] = "ERROR"
                    errors.append("launcher exited without observable Lean execution")
                    checked = False
                return errors, checked, usage
            # Even an exit-0 prefix can omit a later placeholder or audit failure.
            if stream_truncated:
                return [COMPILER_OUTPUT_LIMIT], False, usage
            diagnostic = ""
            if code or version_info is not None:
                # The launcher already caps this log. Avoid a second head/tail
                # split through a path or a long source diagnostic before masking.
                diagnostic, truncated = self._read_bounded_output(output, limit=MAX_COMPILER_LOG_BYTES)
                if truncated:
                    return [COMPILER_OUTPUT_LIMIT], False, usage
            if version_info is not None:
                match = re.search(r"^ProofMeshSelfcheckLean:([0-9A-Za-z.+-]{1,80})\r?$", diagnostic, re.M)
                if match:
                    version_info["lean_version"] = match[1]
            paths = _diagnostic_paths.get()
            if paths is not None:
                source_path = str(cmd[-1])
                paths.add(source_path)
                if os.name == "nt":
                    paths.add(source_path.replace("\\", "/"))

            def redact(text):
                project = Path(self.project_dir or ".").resolve()
                return self._redact_diagnostic_paths(text, (
                    (path, "Proof.lean"), (cmd[-1], "Proof.lean"),
                    (home_dir, "<home>"), (tmp, "<tmp>"),
                    (self.project_dir, "<project>"), (project, "<project>"),
                    (self.lean_bin, "<lean-bin>"), (Path.home(), "<home>"),
                    (tempfile.gettempdir(), "<tmp>"),
                    *((overlay, "<overlay>") for overlay in overlays),
                ))

            if code:
                if usage.cgroup_oom_kill:
                    return ["compiler cgroup reported an OOM kill"], False, usage
                if code in (137, -getattr(signal, "SIGKILL", 9)):
                    return ["compiler process killed by sandbox OOM or SIGKILL (exit 137)"], False, usage
                if memory_limit := lean_memory_limit_diagnostic(diagnostic, code):
                    return [redact(memory_limit)], False, usage
                if reported_out_of_memory(diagnostic):
                    # A container kill may not surface as 137; Lean still says so.
                    return ["compiler reported out of memory"], False, usage
                if code in (124, 143, -signal.SIGTERM):
                    return ["compiler process exceeded its sandbox time budget"], False, usage
                error, imports, in_body = lean_error_context(diagnostic, source)
                missing = MISSING_OBJECT.fullmatch(error[3]) if error and not in_body else None
                direct_module = direct_import_missing_object(error, imports, in_body)
                root_built = bool(missing and direct_module
                                  and root_package_built(missing[1], direct_module))
                if root_built and (evidence := _compile_evidence.get()) is not None:
                    evidence["missing_import_root_built"] = True
                # Source matching and package probes require the original compiler
                # namespace. Only compact text after removing local paths.
                if error and not in_body and not root_built and (
                    missing and dependency_object_failure(error, imports, in_body)
                    or re.fullmatch(r"unknown module prefix '[^']+'", error[3])
                ):
                    prefix = "verifier dependency missing: "
                    message = self._compact_compiler_diagnostic(redact(diagnostic[error.start():]),
                                                                limit=MAX_DIAGNOSTIC_CHARS - len(prefix))
                    return [prefix + message], False, usage
                lean_error = code == 1 and self._has_source_diagnostic(
                    diagnostic, str(cmd[-1]), errors_only=True, before_line=audit_line)
                exit_message = f"compiler process exited with code {code}"
                message = self._compact_compiler_diagnostic(redact(diagnostic), fallback_prefix=exit_message + "\n")
                return [message or exit_message], lean_error, usage
            if not allow_sorry:
                output.seek(0)
                if any(b"declaration uses 'sorry'" in line for line in output):
                    return ["compiler reported a placeholder in a strict proof"], True, usage
            if audit_target:
                size = output.seek(0, os.SEEK_END)
                output.seek(max(0, size - 8192))
                tail = output.read().decode(errors="replace").rstrip()
                name = re.escape(audit_target)
                if not re.search(rf"^'{name}' does not depend on any axioms\Z", tail, re.M):
                    match = re.search(rf"^'{name}' depends on axioms:\s*\[([^\]]+)\]\Z", tail, re.M)
                    if not match:
                        return ["missing or malformed Lean axiom report"], False, usage
                    axioms = {item.strip() for item in match[1].split(",")}
                    forbidden = axioms - STANDARD_AXIOMS
                    if forbidden:
                        return [redact("unapproved axioms: " + ", ".join(sorted(forbidden)))], True, usage
            elif observed is None:
                output.seek(max(0, output.seek(0, os.SEEK_END) - 8192))
                lines = output.read().decode(errors="replace").splitlines()
                if f'"{LEAN_START_MARKER}" : String' not in lines:
                    return ["launcher exited without observable Lean execution"], False, usage
            return [], True, usage

    def compile_overlay(self, source, output, relative, dependencies, *, l2=False, image_id=None):
        if not l2 and not self.supports_l1_overlays():
            raise ValueError("Lean overlays require a local compiler environment")
        module_source = source / relative.with_suffix(".lean")
        olean = output / relative.with_suffix(".olean")
        olean.parent.mkdir(parents=True, exist_ok=True)
        lean_options = self._lean_options(l2)
        limits = self.slot_limits(l2)
        budget = self.l2_timeout if l2 else self.l1_timeout
        if self.active_sandbox == "bwrap":
            inner, kill_after, outer = _sandbox_timeouts(budget)
            command = build_l1_bwrap_command(source, lean_bin=self.lean_bin, project_dir=self.project_dir,
                                             memory=limits["memory"], pids_limit=self.l1_pids_limit,
                                             cpus=limits["cpus"], timeout=inner, kill_after=kill_after,
                                             use_systemd_scope=self.use_systemd_scope, lean_options=lean_options,
                                             overlays=dependencies, overlay_build=(output, relative))
            local, lean_path = True, ()
        else:
            outer = budget
            command = ["lake", "env", "lean", *lean_options, "-R", str(source), "-o", str(olean),
                       str(module_source)]
            local, lean_path = True, tuple(dependencies)
        with self.workspace_reader(), self._compile_slots, tempfile.TemporaryFile() as diagnostic:
            code, _ = _run_with_log_limit(command, output=diagnostic, cwd=self.project_dir, timeout=outer,
                                          local=local, lean_bin=self.lean_bin, lean_path=lean_path)
            if code:
                message, _ = self._read_bounded_output(diagnostic, keep_tail=True)
                message = self._compact_compiler_diagnostic(message)
                raise ValueError(f"overlay compilation failed (exit {code}): {message}")

    @staticmethod
    def _compact_compiler_diagnostic(diagnostic, *, limit=MAX_DIAGNOSTIC_CHARS, fallback_prefix=""):
        if len(diagnostic) < limit:
            return diagnostic
        # Keep each error and its continuation lines ahead of warnings and info.
        blocks = []
        start = None
        for header in LEAN_DIAGNOSTIC_HEADER.finditer(diagnostic):
            if start is not None:
                block = diagnostic[start:min(header.start(), start + limit)]
                blocks.append(block)
                limit -= len(block)
                if not limit:
                    return "".join(blocks)
            start = header.start() if header[3] == "error" else None
        if start is not None:
            blocks.append(diagnostic[start:start + limit])
        if blocks:
            return "".join(blocks)
        if fallback_prefix:
            # A current worker with an exit status and no error must not look
            # like a legacy receipt that lost an error at the display limit.
            return fallback_prefix + diagnostic[-(limit - len(fallback_prefix)):]
        return diagnostic[:limit]

    @staticmethod
    def _candidate_errors(diagnostic, source_path):
        """Locate errors in this invocation's source, not in dependency files.

        A relative basename is also accepted because Lean may shorten its
        input path. Mixed dependency errors are conservatively not reclassified.
        """
        normalized = diagnostic.replace("\r\n", "\n").replace("\r", "\n")
        headers = list(re.finditer(
            r"^(.+?\.lean):(\d+):(\d+): (error|warning|info)(?=[:(])", normalized, re.M))

        def key(path):
            path = path.replace("\\", "/")
            return path.casefold() if os.name == "nt" else path

        accepted = {key(source_path), key(source_path.replace("\\", "/").rsplit("/", 1)[-1])}
        failures = []
        for i, match in enumerate(headers):
            if match[4] != "error":
                continue
            if key(match[1]) not in accepted:
                return []
            end = headers[i + 1].start() if i + 1 < len(headers) else len(normalized)
            failures.append((int(match[2]), normalized[match.end():end]))
        return failures

    @staticmethod
    def _has_source_diagnostic(diagnostic, source_path=None, *, errors_only=False, before_line=None):
        def key(path):
            path = path.replace("\\", "/")
            return path.casefold() if os.name == "nt" else path

        # Live runs must match their own generated source; imported zero-call
        # receipts have no trusted source path, so any Lean file diagnostic
        # contradicts a claim that the compiler never ran.
        accepted = None
        if source_path is not None:
            source = key(source_path)
            accepted = {source, source.rsplit("/", 1)[-1]}
        severities = "error" if errors_only else "error|warning|info"
        return any((accepted is None or key(match[1]) in accepted)
                   and (before_line is None or int(match[2]) < before_line) for match in re.finditer(
                       rf"^(.+?\.lean):(\d+):\d+: (?:{severities})(?=[: (])", diagnostic, re.M))

    @staticmethod
    def _observe_lean_invocation(diagnostic, observed, *, any_source=False):
        """Record compiler evidence, not just successful spawning of Lake."""
        normalized = diagnostic.replace("\r\n", "\n").replace("\r", "\n")
        if f'"{LEAN_START_MARKER}" : String' in normalized.splitlines():
            evidence = "lean_marker"
        elif Verifier._has_source_diagnostic(
                normalized, None if any_source else observed.get("requested_command", ["Proof.lean"])[-1]):
            evidence = "lean_diagnostic"
        elif observed.get("axioms") or "ambiguous" in observed.get("axiom_report_issues", {}).values():
            evidence = "lean_axiom_report"
        else:
            # A launcher failure or timeout before any Lean output is ambiguous.
            observed["compiler_invoked"] = None
            return
        observed.update(compiler_invoked=True, launcher_invoked=True,
                        compiler_invocation_evidence=evidence)

    @staticmethod
    def _redact_diagnostic_paths(diagnostic, replacements):
        """Mask specific worker paths first, including mixed Windows separators."""
        paths = dict.fromkeys((str(path).rstrip("/\\"), label) for path, label in replacements if path)
        for raw, label in sorted(paths, key=lambda pair: len(pair[0]), reverse=True):
            # A filesystem root, drive or UNC share would rewrite unrelated paths.
            if not ntpath.splitdrive(raw)[1] or not (os.path.isabs(raw) or ntpath.isabs(raw)):
                continue
            pattern = re.escape(raw.replace("\\", "/")).replace("/", r"[\\/]")
            diagnostic = re.sub(pattern, label, diagnostic, flags=re.IGNORECASE)
        return diagnostic

    @staticmethod
    def _read_bounded_output(output, limit=None, *, keep_tail=False):
        if limit is None:
            limit = MAX_BENCHMARK_LOG_BYTES
        if keep_tail and output.seek(0, os.SEEK_END) > limit:
            # Keep the header and the end of oversized logs. Drop the first
            # partial tail line so an arbitrary suffix can't become a header.
            output.seek(0)
            head = output.read(limit // 2)
            output.seek(-(limit - len(head)), os.SEEK_END)
            tail = output.read(limit - len(head)).partition(b"\n")[2]
            return (head + b"\n" + tail).decode("utf-8", errors="replace"), True
        output.seek(0)
        raw = output.read(limit + 1)
        truncated = len(raw) > limit
        if truncated:
            raw = raw[:limit]
        return raw.decode("utf-8", errors="replace"), truncated

    @staticmethod
    def _reported_axiom_names(diagnostic):
        normalized = diagnostic.replace("\r\n", "\n").replace("\r", "\n")
        return set(re.findall(
            rf"^'({DECLARATION_NAME})' (?:does not depend on any axioms|depends on axioms:\s*\[[^\]]*\])$",
            normalized, re.M))

    @staticmethod
    def _module_result(diagnostic, code, usage, targets, observed, *, timed_out=False, truncated=False):
        normalized = diagnostic.replace("\r\n", "\n").replace("\r", "\n")
        observed.update(diagnostic=diagnostic, exit_code=code, axioms={}, axiom_report_issues={})
        errors = [f"Lean exited with code {code}"] if code else []
        if truncated:
            observed["diagnostic_truncated"] = True
            errors.append("compiler output exceeded log size limit")
        if "declaration uses 'sorry'" in normalized:
            errors.append("compiler reported a placeholder in a strict proof")
        for name in targets:
            pattern = rf"^'{re.escape(name)}' (?:does not depend on any axioms|depends on axioms:\s*\[([^\]]*)\])$"
            reports = re.findall(pattern, normalized, re.M)
            if len(reports) != 1:
                observed["axiom_report_issues"][name] = "ambiguous" if reports else "missing"
                errors.append(f"{name}: missing or ambiguous axiom report")
                continue
            axioms = {item.strip() for item in reports[0].split(",") if item.strip()}
            observed["axioms"][name] = sorted(axioms)
            if forbidden := axioms - STANDARD_AXIOMS:
                observed["axiom_report_issues"][name] = "unapproved"
                errors.append(f"{name}: unapproved axioms: {', '.join(sorted(forbidden))}")
        if timed_out or code:
            if code is not None and code < 0:
                observed["termination_signal"] = -code
            if timed_out or code == 124:
                observed["status"] = "TIMEOUT"
            elif memory_limit := lean_memory_limit_diagnostic(normalized, code):
                observed["status"] = "RESOURCE_LIMIT"
                errors.append(memory_limit)
            elif (code in (137, -getattr(signal, "SIGKILL", 9)) or reported_out_of_memory(normalized)):
                # A cgroup OOM kill inside a container does not always reach the
                # launcher as 137, so Lean's own message is an equivalent verdict.
                observed["status"] = "RESOURCE_LIMIT"
                errors.append("compiler process killed by sandbox OOM (exit 137)"
                              if code == 137 or code == -getattr(signal, "SIGKILL", 9)
                              else "compiler reported out of memory")
            elif code < 0 or code in (143,):
                # A direct SIGTERM is a time budget or supervisor event, not an OOM.
                observed["status"] = "ERROR"
            else:
                observed["status"] = "COMPILE_FAILED"
            checked = observed["status"] in ("TIMEOUT", "COMPILE_FAILED") and bool(
                re.search(r"\.lean:\d+:\d+: error", normalized))
            return errors, checked, usage
        observed["status"] = "AUDIT_FAILED" if errors else "VERIFIED"
        return errors, True, usage


def project_revision(project=None):
    """Revision of the pinned project, when the deployment publishes one.

    The old sibling-image probe read an OCI label. In-place execution can only read
    what the deployment exposes, so a missing marker means "not checkable here".
    """
    for name in ("PROOFMESH_PROJECT_REVISION", "PROOFMESH_IMAGE_REVISION"):
        value = os.getenv(name)
        if value:
            return value
    try:
        return (Path(project or ".") / ".proofmesh-revision").read_text(encoding="utf-8").strip() or None
    except OSError:
        return None


def local_toolchain(verifier):
    """Return the Lean toolchain spelling this Worker's project pins, if readable."""
    project = Path(verifier.project_dir or os.getenv("PROOFMESH_LEAN_PROJECT") or ".").resolve()
    try:
        return (project / "lean-toolchain").read_text(encoding="utf-8").strip() or None
    except (OSError, UnicodeError):
        return None


def verify_toolchain_baseline(verifier, baseline):
    """Validate the Worker's own Lean workspace against the pinned policy baseline.

    The container is the sandbox, so there is no sibling image to inspect: the
    trustworthy facts are the toolchain file, the exact ``lake-manifest.json`` bytes
    and the admission probes. Image provenance is the deployer's responsibility.
    """
    if (not isinstance(baseline, dict)
            or baseline.keys() - {"lean_toolchain", "lake_manifest_sha256", "project_revision", "goldbach_commit"}
            or not {"lean_toolchain", "lake_manifest_sha256"} <= baseline.keys()):
        raise ValueError("invalid verifier baseline")
    project = Path(verifier.project_dir or os.getenv("PROOFMESH_LEAN_PROJECT") or ".").resolve()
    try:
        toolchain = (project / "lean-toolchain").read_text(encoding="utf-8").strip()
        manifest = (project / "lake-manifest.json").read_bytes()
    except OSError as exc:
        raise ValueError("verifier project must expose lean-toolchain and lake-manifest.json") from exc
    if toolchain != baseline["lean_toolchain"]:
        raise ValueError("Lean toolchain does not match the pinned verifier baseline")
    if hashlib.sha256(manifest).hexdigest() != baseline["lake_manifest_sha256"]:
        raise ValueError("lake-manifest.json does not match the pinned verifier baseline")
    expected = baseline.get("project_revision") or baseline.get("goldbach_commit")
    actual = project_revision(project)
    if expected and actual and actual != expected:
        raise ValueError("project revision does not match the pinned verifier baseline")


class AdmissionProbeError(ValueError):
    """An admission failure whose message is safe for routine Worker logs."""

    def __init__(self, stage, *, resource_limit=False):
        if resource_limit:
            detail = " (RESOURCE_LIMIT). Check the Worker's compiler memory and timeout settings."
        elif stage == "certificate export":
            detail = ". Check the pinned project and its checklemma executable."
        else:
            detail = ". Check the pinned Lean toolchain, Lake project and probe imports."
        super().__init__(f"Verifier admission {stage} failed{detail}")


@contextmanager
def admission_probe(stage):
    """Label local probe failures without copying compiler output into logs."""
    try:
        yield
    except AdmissionProbeError:
        raise
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        raise AdmissionProbeError(stage, resource_limit=isinstance(exc, subprocess.TimeoutExpired)) from exc


def compile_probes(verifier, probes):
    """Compile every admission probe here; raise on the first one that fails."""
    signature = "theorem proofMeshAdmission : True"
    passed = {}
    for name, imports in probes.items():
        source = "".join(f"import {module}\n" for module in imports) + signature + " := by trivial\n"
        with admission_probe("L1 compilation"):
            result = verifier.verify(source, signature, allow_sorry=True, allowed_imports=imports)
        if not result.ok or not result.compiler_checked:
            raise AdmissionProbeError("L1 compilation", resource_limit=result.execution_class == "RESOURCE_LIMIT")
        passed[name] = True
    return passed


def probe_custom_environment(verifier, baseline, probes):
    """Admission probe for operator-declared import sets, executed in this process."""
    from .admission import parse_probes

    verify_toolchain_baseline(verifier, baseline)
    return compile_probes(verifier, parse_probes(probes))
