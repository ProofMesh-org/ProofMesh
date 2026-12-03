"""Static checks, local Lean compilation, and opt-in container preflight."""

import logging
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path

from .guard import check_lean_source, normalize_sublemma_hygiene, signature_present, visible_source
from .local_config import build_lean_env, find_lake_in_dir

STANDARD_AXIOMS = {"propext", "Classical.choice", "Quot.sound"}
LEAN_OPTIONS = ["-DmaxHeartbeats=400000", "-DautoImplicit=false"]


@dataclass
class VerifyResult:
    ok: bool
    guard_ok: bool
    errors: list[str]
    lean_error_digest: str
    verifiable_fact: str
    duration_ms: int
    peak_rss_mb: float | None
    backend: str
    compiler_checked: bool
    diagnostic: str = ""

    @classmethod
    def failure(cls, backend, message):
        return cls(False, True, [message], message[:300], "", 0, None, backend, False, message)


def prepare_source(source, signature, allow_sorry, target_module, allowed_imports, l2, audit_target):
    """Use identical static checks before local compilation or remote dispatch."""
    source = source if l2 or (audit_target and signature is None) else normalize_sublemma_hygiene(source)
    guard = check_lean_source(source, allowed_imports=set(allowed_imports or ()), target_module=target_module,
                              forbid_global_simp=True, allow_sorry=allow_sorry)
    errors = list(guard.errors)
    if guard.ok and signature is not None and not signature_present(source, signature):
        errors.append("expected exactly one frozen theorem signature")
    if audit_target is not None and not re.fullmatch(r"[A-Za-z][\w]*(?:\.[A-Za-z][\w]*)*", audit_target):
        errors.append("invalid target theorem name")
    return source, guard, errors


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


def build_l1_docker_command(source_path, image, *, timeout, memory, cpus, pids_limit, kill_after=5):
    return [
        "docker", "run", "--rm", "--pull=never", "--network", "none", "--read-only",
        "--pids-limit", str(pids_limit), "--cpus", str(cpus), "--memory", memory, "--memory-swap", memory,
        "--ulimit", "fsize=67108864:67108864", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
        "--user", "1000:1000", "--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=128m",
        "--env", "LAKE_ARTIFACT_CACHE=true", "--env", "LAKE_RESTORE_ARTIFACTS=true",
        "--mount", f"type=bind,src={Path(source_path).resolve()},dst=/proof.lean,readonly",
        image, "timeout", f"--kill-after={kill_after}", str(timeout), "lake", "env", "lean", "--threads=2",
        *LEAN_OPTIONS, "/proof.lean",
    ]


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
                           timeout=None, kill_after=5, use_systemd_scope=True):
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
    command += ["--ro-bind", str(Path(source_path).resolve()), "/tmp/proof.lean"]
    for name, value in env.items():
        command += ["--setenv", name, value]
    command += ["--remount-ro", "/", "--chdir", str(Path(project_dir).resolve()) if project_dir else "/tmp"]
    inner = [str(lake or "lake"), "env", "lean", *LEAN_OPTIONS, "/tmp/proof.lean"]
    if timeout is not None:
        timeout_bin = shutil.which("timeout", path=env["PATH"]) or "timeout"
        inner = [timeout_bin, f"--kill-after={kill_after}", str(timeout), *inner]
    return [*command, *inner]


def build_l2_command(source_path, image, timeout=900):
    """The image contains the pinned Lake project and caches at its WORKDIR."""
    return [
        "docker", "run", "--rm", "--pull=never", "--network", "none", "--read-only",
        "--pids-limit", "128", "--cpus", "6", "--memory", "12g", "--memory-swap", "12g",
        "--ulimit", "fsize=268435456:268435456", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--user", "1000:1000",
        "--tmpfs", "/tmp:rw,nosuid,nodev,size=256m",
        "--env", "LAKE_ARTIFACT_CACHE=true", "--env", "LAKE_RESTORE_ARTIFACTS=true",
        "--mount", f"type=bind,src={Path(source_path).resolve()},dst=/proof.lean,readonly",
        image, "timeout", "--kill-after=10", str(timeout), "lake", "env", "lean", "--threads=6",
        *LEAN_OPTIONS, "/proof.lean",
    ]


def run_toolkit_guards(source_path, *, module, rel_path, community_imports=(),
                       toolkit_dir=None, goldbach_repo=None):
    toolkit_dir = toolkit_dir or os.getenv("PROOFMESH_TOOLKIT_DIR")
    goldbach_repo = goldbach_repo or os.getenv("PROOFMESH_GOLDBACH_REPO")
    if not toolkit_dir or not goldbach_repo:
        return
    script = Path(toolkit_dir, "scripts", "check_guards.py")
    return subprocess.run([sys.executable, str(script), str(source_path), "--repo", str(goldbach_repo),
                           "--module", module, "--rel-path", rel_path,
                           "--community-imports", ",".join(community_imports)],
                          env=build_lean_env(), capture_output=True, text=True, timeout=120, check=True)


def run_compiler(cmd, *, output, cwd, timeout, local, lean_bin=None, temp_home=None):
    env = build_lean_env(lean_bin, temp_home=temp_home)
    if Path(cmd[0]).name == "systemd-run":
        env = _scope_env(env)
    if os.name == "nt":
        executable = shutil.which(cmd[0]) if cmd[0] == "docker" else shutil.which(cmd[0], path=env["PATH"])
        if not executable:
            raise FileNotFoundError(f"missing verifier executable: {cmd[0]}")
        cmd = [executable, *cmd[1:]]
    options = dict(cwd=cwd, env=env, stdout=output, stderr=subprocess.STDOUT)
    if not local or not hasattr(os, "wait4"):
        result = subprocess.run(cmd, timeout=timeout, check=False, **options)
        return result.returncode, None

    # wait4 attributes the high-water mark to this child, even during parallel runs.
    deadline = time.monotonic() + timeout
    with subprocess.Popen(cmd, start_new_session=True, **options) as process:
        while True:
            pid, status, usage = os.wait4(process.pid, os.WNOHANG)
            if pid:
                process.returncode = os.waitstatus_to_exitcode(status)
                divisor = 1024 ** 2 if sys.platform == "darwin" else 1024
                return process.returncode, round(usage.ru_maxrss / divisor, 2)
            if time.monotonic() >= deadline:
                os.killpg(process.pid, signal.SIGKILL)
                raise subprocess.TimeoutExpired(cmd, timeout)
            time.sleep(0.02)


def configured_timeout(value, name, fallback):
    if value is None:
        try:
            value = int(os.environ.get("PROOFMESH_" + name.upper(), fallback))
        except ValueError as exc:
            raise ValueError(f"{name} must be a positive integer") from exc
    if type(value) is not int or value < 1:
        raise ValueError(f"{name} must be a positive integer")
    return value


class VerificationChecks:
    def verify(self, source, expected_signature, *, allow_sorry=False, target_module=None, allowed_imports=None, audit_target=None):
        return self._check(source, expected_signature, allow_sorry, target_module, allowed_imports, l2=False,
                           audit_target=audit_target if self.backend == "lean" and not allow_sorry else None)

    def preflight(self, source, expected_signature, *, target_module=None, allowed_imports=None):
        return self._check(source, expected_signature, False, target_module, allowed_imports, l2=True)

    def check_axioms(self, source, target_theorem, *, allowed_imports=None):
        if not isinstance(target_theorem, str) or not target_theorem:
            raise ValueError("expected target theorem name")
        if self.backend != "lean":
            raise ValueError("axiom audit requires Lean")
        return self._check(source, None, False, target_theorem, allowed_imports, l2=False,
                           audit_target=target_theorem)


class Verifier(VerificationChecks):
    mode = "local"

    def __init__(self, backend=None, project_dir=None, l2_image=None, max_concurrency=None,
                 l1_timeout=None, l2_timeout=None, lean_bin=None, goldbach_repo=None, toolkit_dir=None, *,
                 l1_sandbox=None, l1_image=None, l1_memory_limit=None, l1_pids_limit=64, l1_cpus=2,
                 unsafe_host_l1=False, require_l1_sandbox=False, allow_unsafe_host_env=True):
        self.l1_timeout = configured_timeout(l1_timeout, "l1_timeout", 180)
        self.l2_timeout = configured_timeout(l2_timeout, "l2_timeout", 930)
        if max_concurrency is None:
            max_concurrency = int(os.getenv("PROOFMESH_MAX_CONCURRENT_CHECKS", "2"))
        if type(max_concurrency) is not int or max_concurrency < 1:
            raise ValueError("max_concurrency must be a positive integer")
        self.max_concurrency = max_concurrency
        self._compile_slots = threading.BoundedSemaphore(max_concurrency)
        self.lean_bin = lean_bin or os.getenv("PROOFMESH_LEAN_BIN")
        self.goldbach_repo = goldbach_repo
        self.toolkit_dir = toolkit_dir
        self.l1_sandbox = l1_sandbox or os.getenv("PROOFMESH_L1_SANDBOX", "auto")
        self.l1_image = l1_image or os.getenv("PROOFMESH_L1_IMAGE")
        self.l2_image = l2_image or os.getenv("PROOFMESH_L2_IMAGE")
        if self.l1_sandbox == "docker" and not self.l1_image:
            self.l1_image = self.l2_image
        if self.lean_bin and backend != "mock" and not find_lake_in_dir(self.lean_bin):
            raise ValueError("lean_bin must contain an executable lake")
        if not backend and not (self.lean_bin or shutil.which("lake") or self.l1_image or self.l1_sandbox == "docker"):
            raise ValueError("no Lean toolchain found (lake, lean_bin/PROOFMESH_LEAN_BIN, an L1 image or "
                             "l1_sandbox=docker); for the compile-free demo backend pass "
                             "--verifier-backend mock or Verifier(\"mock\")")
        self.backend = backend or "lean"
        if self.backend not in {"lean", "mock"}:
            raise ValueError("backend must be lean or mock")
        if self.backend == "mock":
            logging.getLogger(__name__).warning(
                "MOCK BACKEND enabled: static checks only, no Lean compilation and no axiom audit")
        self.project_dir = project_dir or os.getenv("PROOFMESH_LEAN_PROJECT")
        self.l1_memory_limit = l1_memory_limit if l1_memory_limit is not None else os.getenv("PROOFMESH_L1_MEMORY_LIMIT", "8g")
        if not re.fullmatch(r"[0-9]+[gGmM]", self.l1_memory_limit) or not self.l1_memory_limit[:-1].strip("0"):
            raise ValueError("l1_memory_limit must be a positive size such as 8g or 512m")
        self.l1_pids_limit = configured_timeout(l1_pids_limit, "l1_pids_limit", 64)
        self.l1_cpus = configured_timeout(l1_cpus, "l1_cpus", 2)
        # PROOFMESH_UNSAFE_HOST_L1 stays available for direct single-operator construction such as a
        # test fixture. The entry points that compile untrusted member source (the Host and the
        # worker) pass allow_unsafe_host_env=False, so a leftover variable cannot drop a sandbox
        # requirement there.
        self.unsafe_host_l1 = unsafe_host_l1 or (allow_unsafe_host_env
                                                 and os.getenv("PROOFMESH_UNSAFE_HOST_L1") == "1")
        self.require_l1_sandbox = require_l1_sandbox
        self.use_systemd_scope = True
        self.active_sandbox = self.resolve_l1_sandbox() if self.backend == "lean" else "none"
        if self.unsafe_host_l1:
            logging.getLogger(__name__).warning(
                "UNSAFE HOST L1 enabled: Lean may execute directly on the verifier host")

    def resolve_l1_sandbox(self):
        mode = self.l1_sandbox
        path = build_lean_env(self.lean_bin)["PATH"]
        docker = shutil.which("docker") if os.name == "nt" else shutil.which("docker", path=path)
        bwrap = sys.platform.startswith("linux") and shutil.which("bwrap", path=path)
        if mode == "docker":
            if not (self.l1_image and docker):
                raise ValueError("L1 Docker requires an L1 image and the docker executable")
            return mode
        if mode not in ("bwrap", "auto", "none"):
            raise ValueError("unknown L1 sandbox mode")
        if mode == "auto" and self.l1_image and docker:
            return "docker"
        if mode in ("bwrap", "auto") and bwrap and _probe((*_bwrap_rootfs(bwrap), "--chdir", "/", "/bin/true")):
            scope = _scope_command(self.l1_memory_limit, self.l1_cpus, self.l1_pids_limit)
            self.use_systemd_scope = _probe((*scope, "/bin/true"), systemd=True)
            if not self.use_systemd_scope and not self.unsafe_host_l1:
                raise ValueError("L1 bwrap requires systemd-run --user --scope with memory, PID and CPU limits")
            return "bwrap"
        if mode == "bwrap":
            raise ValueError("L1 bwrap requires Linux and a working bwrap executable")
        if (self.require_l1_sandbox or mode == "none") and not self.unsafe_host_l1:
            raise ValueError("unsandboxed L1 requires --unsafe-host-l1")
        return "none"

    def _check(self, source, signature, allow_sorry, target_module, allowed_imports, l2, audit_target=None):
        start = time.monotonic()
        backend = "docker" if l2 else self.backend
        if l2 and target_module:
            audit_target = target_module
        source, guard, errors = prepare_source(source, signature, allow_sorry, target_module, allowed_imports,
                                              l2, audit_target)
        if (backend == "lean" or l2) and not allow_sorry and audit_target is None:
            declaration = re.match(r"theorem ([A-Za-z][\w]*(?:\.[A-Za-z][\w]*)*)(?=\s)", signature or "")
            if declaration:
                audit_target = declaration[1]
                if audit_target == "goal":
                    visible = visible_source(source)
                    matches = re.findall(r"^\s*namespace\s+(ProofMesh\.Node_[A-Za-z0-9_]+)\s*$", visible or "", re.M)
                    if len(matches) == 1:
                        audit_target = f"{matches[0]}.goal"
                    elif len(matches) > 1:
                        errors.append("ambiguous ProofMesh.Node namespace; pass explicit audit_target")
            else:
                errors.append("strict verification requires an audit target or a frozen theorem signature")
        compiled = False
        peak = None
        if not errors:
            if backend == "mock":
                # A deterministic transport fixture. Recognize the demo's explicit failure.
                if re.search(r"^\s*(?:by\s+)?fail\b", source, re.M):
                    errors.append("mock: explicit failing tactic")
            elif l2 and not self.l2_image:
                errors.append("PROOFMESH_L2_IMAGE is required for Docker preflight")
            else:
                try:
                    with self._compile_slots:
                        if l2 and target_module:
                            with tempfile.TemporaryDirectory() as tmp:
                                path = Path(tmp, "Proof.lean")
                                path.write_text(source, encoding="utf-8")
                                run_toolkit_guards(path, module=target_module, toolkit_dir=self.toolkit_dir,
                                                   goldbach_repo=self.goldbach_repo,
                                                   rel_path="lean/" + target_module.replace(".", "/") + ".lean",
                                                   community_imports=sorted(m for m in allowed_imports or ()
                                                                            if m.startswith("Conjectures.")))
                        if audit_target:
                            errors, compiled, peak = self._compile(source, l2, False, audit_target)
                        else:
                            errors, compiled, peak = self._compile(source, l2, allow_sorry)
                except subprocess.CalledProcessError as exc:
                    errors.append("toolkit guard failed: " + (exc.stderr or exc.stdout or str(exc))[:4096])
                except (OSError, subprocess.TimeoutExpired) as exc:
                    errors.append(str(exc))
        fact = ""
        if compiled:
            fact = ("Lean rejected the generated source" if errors else
                    "Lean elaborated a draft with placeholders permitted" if allow_sorry else
                    "Lean compiled the frozen theorem")
        return VerifyResult(not errors, guard.ok, errors, " ".join(" ".join(errors).split())[:300],
                            fact, round((time.monotonic() - start) * 1000), peak, backend, compiled,
                            "\n".join(errors)[:4096])

    def _compile(self, source, l2, allow_sorry, audit_target=None):
        with tempfile.TemporaryDirectory() as tmp, tempfile.TemporaryFile() as output:
            path = Path(tmp, "Proof.lean")
            home_dir = Path(tmp, "home")
            home_dir.mkdir()
            if audit_target:
                source += f"\n#print axioms {audit_target}\n"
            path.write_text(source, encoding="utf-8")
            use_local_wait4 = not l2
            outer_timeout = self.l2_timeout if l2 else self.l1_timeout
            if l2:
                # The container runs as an unprivileged user.
                path.chmod(0o644)
                grace = min(30, self.l2_timeout // 10)
                cmd = build_l2_command(path, self.l2_image, timeout=self.l2_timeout - grace)
            elif self.active_sandbox == "docker":
                path.chmod(0o644)
                inner_timeout, kill_after, outer_timeout = _sandbox_timeouts(self.l1_timeout)
                cmd = build_l1_docker_command(path, self.l1_image, timeout=inner_timeout,
                                              kill_after=kill_after, memory=self.l1_memory_limit,
                                              cpus=self.l1_cpus, pids_limit=self.l1_pids_limit)
                use_local_wait4 = False
            elif self.active_sandbox == "bwrap":
                inner_timeout, kill_after, outer_timeout = _sandbox_timeouts(self.l1_timeout)
                cmd = build_l1_bwrap_command(path, lean_bin=self.lean_bin, project_dir=self.project_dir,
                                             memory=self.l1_memory_limit, pids_limit=self.l1_pids_limit,
                                             cpus=self.l1_cpus, timeout=inner_timeout, kill_after=kill_after,
                                             use_systemd_scope=self.use_systemd_scope)
            else:
                cmd = ["lake", "env", "lean", *LEAN_OPTIONS, str(path)]
            code, peak = run_compiler(cmd, output=output, cwd=self.project_dir,
                                      timeout=outer_timeout, local=use_local_wait4,
                                      lean_bin=self.lean_bin, temp_home=home_dir)
            output.seek(0)
            diagnostic = output.read(4 * 4096).decode(errors="replace")[:4096]
            if code:
                if code == 137 and not diagnostic.strip():
                    return ["compiler process killed by sandbox OOM or SIGKILL (exit 137)"], False, peak
                lean_error = code == 1 and bool(re.search(r"\.lean:\d+:\d+: error", diagnostic))
                return [diagnostic or f"compiler process exited with code {code}"], lean_error, peak
            if not allow_sorry:
                output.seek(0)
                if any(b"declaration uses 'sorry'" in line for line in output):
                    return ["compiler reported a placeholder in a strict proof"], True, peak
            if audit_target:
                size = output.seek(0, os.SEEK_END)
                output.seek(max(0, size - 8192))
                tail = output.read().decode(errors="replace").rstrip()
                name = re.escape(audit_target)
                if not re.search(rf"^'{name}' does not depend on any axioms\Z", tail, re.M):
                    match = re.search(rf"^'{name}' depends on axioms:\s*\[([^\]]+)\]\Z", tail, re.M)
                    if not match:
                        return ["missing or malformed Lean axiom report"], True, peak
                    axioms = {item.strip() for item in match[1].split(",")}
                    forbidden = axioms - STANDARD_AXIOMS
                    if forbidden:
                        return ["unapproved axioms: " + ", ".join(sorted(forbidden))], True, peak
            return [], True, peak
