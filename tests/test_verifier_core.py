"""Core unit tests for the static guard, mock Verifier, admission helpers, and toolchain."""

from __future__ import annotations

import os
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

import proofmesh.verifier as verifier_module
from proofmesh import local_config
from proofmesh.admission import digest, fingerprint, normalize_tier, validate_host_url
from proofmesh.guard import check_lean_source, check_scoped_fragment
from proofmesh.verifier import Verifier


LEAN_MEMORY_ABORT = (
    "libc++abi: terminating due to uncaught exception of type lean::memory_exception: "
    "excessive memory consumption detected at 'interpreter' "
    "(potential solution: increase memory consumption threshold)"
)


def test_guard_accepts_clean_proof_and_rejects_forbidden_constructs():
    clean = "import Mathlib\ntheorem goal : True := by trivial\n"
    assert check_lean_source(clean, allowed_imports={"Mathlib"}).ok

    assert not check_lean_source("theorem goal : True := by sorry\n").ok
    assert check_lean_source("theorem goal : True := by sorry\n", allow_sorry=True).ok
    assert not check_lean_source("axiom bad : False\ntheorem goal : True := by trivial\n").ok
    assert not check_lean_source("theorem goal : True := by\n  native_decide\n").ok
    assert not check_lean_source("import Custom.Unapproved\ntheorem goal : True := by trivial\n", allowed_imports=set()).ok


def test_scoped_fragment_accepts_local_modifier_instances():
    """#410 §4 addenda: `local` anywhere in the command prefix scopes the instance."""
    assert check_scoped_fragment("local instance : Inhabited Unit := ⟨()⟩") == []
    assert check_scoped_fragment("local noncomputable instance : Inhabited Unit := ⟨()⟩") == []
    assert check_scoped_fragment("noncomputable local instance : Inhabited Unit := ⟨()⟩") == []
    assert check_scoped_fragment(
        "section S\nlocal noncomputable instance : Inhabited Unit := ⟨()⟩\nend S"
    ) == []


def test_scoped_fragment_rejects_global_instances_and_orphan_block_end():
    assert check_scoped_fragment("instance : Inhabited Unit := ⟨()⟩") != []
    assert check_scoped_fragment("noncomputable instance : Inhabited Unit := ⟨()⟩") != []
    assert check_scoped_fragment("export Nat (succ)") != []
    assert check_scoped_fragment("-/ orphan terminator") != []
    assert check_scoped_fragment(
        "local instance : Inhabited Unit := ⟨()⟩\ninstance : Inhabited Foo := ⟨()⟩"
    ) != []
    assert check_scoped_fragment("/- ok -/\ntheorem goal : True := by trivial") == []


def test_guard_preserves_token_boundaries_after_local_simp():
    assert check_lean_source("@[local simp] theorem goal : True := by trivial\n").ok
    for declaration in ("axiom evil : False", "partial def loop : Nat := loop"):
        source = (
            "def benign := 1@[local simp]" + declaration + "\n"
            "theorem goal : True := by trivial\n"
        )
        result = check_lean_source(source)
        assert not result.ok
        assert any("not allowed" in error for error in result.errors)


def test_guard_rejects_variable_hypotheses_for_frozen_statements():
    assert check_lean_source("def variable_count : Nat := 1\ntheorem goal : True := by trivial\n").ok
    signature = "theorem goal : 1 = 2"
    source = "variable (h : False)\n" + signature + " := False.elim h\n"
    verifier = Verifier("mock")

    result = verifier.verify(source, signature, target_module=None, allowed_imports=())

    assert not result.ok
    assert not result.guard_ok
    assert result.errors == [
        'line 1: "variable" is not allowed in a proof file (code or comment)'
    ]
    assert not result.compiler_checked


def test_mock_verifier_checks_proof_and_template():
    v = Verifier("mock")
    sig = "theorem Conjectures.Demo.Check : True"
    ok = v.verify(f"{sig} := by trivial\n", sig, target_module="Conjectures.Demo.Check", allowed_imports=())
    assert ok.ok and ok.guard_ok

    bad = v.verify(f"{sig} := by sorry\n", sig, target_module="Conjectures.Demo.Check", allowed_imports=())
    assert not bad.ok

    tpl = v.verify_template(f"{sig} := by sorry\n", sig, target_module="Conjectures.Demo.Check", allowed_imports=())
    assert tpl.ok


@pytest.mark.parametrize(
    ("exit_code", "diagnostic", "execution_class", "module_status"),
    [
        (134, LEAN_MEMORY_ABORT, "RESOURCE_LIMIT", "RESOURCE_LIMIT"),
        (-signal.SIGABRT, LEAN_MEMORY_ABORT, "RESOURCE_LIMIT", "RESOURCE_LIMIT"),
        (1, "{path}:2:5: error: " + LEAN_MEMORY_ABORT, "LEAN_DIAG", "COMPILE_FAILED"),
        (134, "{path}:2:5: error: " + LEAN_MEMORY_ABORT, "ENV_FAULT", "COMPILE_FAILED"),
        (134, "note: Lean mentioned lean::memory_exception", "ENV_FAULT", "COMPILE_FAILED"),
        (0, f'{LEAN_MEMORY_ABORT}\n"{verifier_module.LEAN_START_MARKER}" : String', None, "VERIFIED"),
    ],
)
def test_lean_memory_limit_requires_a_runtime_abort(
    tmp_path, monkeypatch, exit_code, diagnostic, execution_class, module_status
):
    def compile_fixture(command, *, output, **_options):
        output.write(diagnostic.format(path=command[-1]).encode("utf-8") + b"\n")
        return exit_code, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    monkeypatch.setattr(verifier_module, "cgroup_v2_memory", lambda: None)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                        compile_lock_path=tmp_path / "compiler.lock")
    sig = "theorem demo : True"
    result = verifier.verify(f"{sig} := by\n  trivial\n", sig, allow_sorry=True)
    assert result.execution_class == execution_class
    assert result.ok == (exit_code == 0)

    observed = {}
    errors, _, _ = verifier._module_result(diagnostic.format(path="demo.lean"), exit_code, None, (), observed)
    assert observed["status"] == module_status

    if execution_class == "RESOURCE_LIMIT":
        receipt = result.receipt()
        assert "memory limit (-M)" in receipt["diagnostic"]
        assert LEAN_MEMORY_ABORT in receipt["diagnostic"]
        assert any("memory limit (-M)" in item for item in errors)
        assert receipt["retryable"] and not receipt["counts_toward_job_outcome"]
        assert not receipt["compiler_checked"]
        assert "compile_cgroup_oom_kill" not in receipt["resource_limits"]
    elif execution_class == "LEAN_DIAG":
        assert result.compiler_checked and result.counts_toward_job_outcome


def test_bwrap_certificate_command_mounts_overlay_paths(tmp_path):
    overlay = tmp_path / "overlay cache"
    overlay.mkdir()
    command = verifier_module.build_l1_bwrap_command(
        None,
        lean_bin=None,
        project_dir=tmp_path,
        memory="8g",
        pids_limit=64,
        cpus=2,
        use_systemd_scope=False,
        lake_args=["sh", "-c", "true"],
        overlays=(overlay,),
    )
    assert any(
        command[index:index + 3] == ["--ro-bind", str(overlay.resolve()), str(overlay.resolve())]
        for index in range(len(command) - 2)
    )


def test_certificate_export_passes_overlays_to_bwrap(tmp_path, monkeypatch):
    overlay = tmp_path / "overlay cache"
    overlay.mkdir()
    verifier = Verifier(
        "lean",
        project_dir=tmp_path,
        l1_sandbox="none",
        unsafe_host_l1=True,
        compile_lock_path=tmp_path / "compiler.lock",
    )
    verifier.active_sandbox = "bwrap"
    captured = {}

    def build_command(*_args, **kwargs):
        captured.update(kwargs)
        return ["true"]

    monkeypatch.setattr(verifier_module, "build_l1_bwrap_command", build_command)
    monkeypatch.setattr(verifier_module, "run_compiler", lambda *_args, **_kwargs: (0, None))
    with tempfile.TemporaryFile() as log:
        code = verifier.certificate_export(
            ["sh", "-c", "true"], root=tmp_path, log=log, overlays=(overlay,)
        )
    assert code == 0
    assert captured["overlays"] == (overlay,)


def test_certificate_materializes_overlay_iterator_once_for_search_and_mounts(tmp_path):
    from proofmesh import goldbach

    class StopExport(Exception):
        pass

    class Export:
        l2_timeout = 10

        def certificate_export(self, payload, *, root, log, timeout, overlays):
            assert overlays == (first.resolve(), second.resolve())
            assert payload[6] == os.pathsep.join(map(str, overlays))
            assert timeout == self.l2_timeout
            raise StopExport

    first, second = tmp_path / "first cache", tmp_path / "second"
    first.mkdir()
    second.mkdir()
    module = "Conjectures.Demo.Sample"
    with pytest.raises(StopExport):
        goldbach.certificate(Export(), f"theorem {module} : True := by trivial\n", module, "True", [],
                             overlays=(path for path in (first, second)))


def test_certificate_overlay_mounts_reject_private_paths_and_leave_source_mode_alone(tmp_path, monkeypatch):
    home = tmp_path / "user"
    monkeypatch.setattr(Path, "home", lambda: home)
    project = tmp_path / "project"
    project.mkdir()
    opts = dict(lean_bin=None, project_dir=project, memory="8g", pids_limit=64, use_systemd_scope=False)
    payload = ["sh", "-c", "true"]
    empty = verifier_module.build_l1_bwrap_command(None, lake_args=payload, overlays=(), **opts)
    assert empty[-len(payload):] == payload
    assert empty == verifier_module.build_l1_bwrap_command(None, lake_args=payload, **opts)
    for private in (home, home / ".ssh" / "keys", home / ".config" / "secret"):
        with pytest.raises(ValueError, match="private L1 sandbox mount"):
            verifier_module.build_l1_bwrap_command(None, lake_args=payload, overlays=(private,), **opts)
    source = project / "Proof.lean"
    command = verifier_module.build_l1_bwrap_command(source, overlays=(tmp_path / "cache",), **opts)
    assert "/tmp/proofmesh-overlay-0" in command
    assert command[-1] == "/tmp/proof.lean"


@pytest.mark.skipif(sys.platform != "linux" or not shutil.which("bwrap"), reason="requires Linux bubblewrap")
def test_certificate_bwrap_mount_permissions(tmp_path):
    # Exercise the actual mount arguments in an isolated mount namespace. The
    # fixed shell fixture only checks file permissions and never invokes Lean.
    project, scratch, overlay = (tmp_path / name for name in ("project", "scratch", "cache directory"))
    for path in (project, scratch, overlay):
        path.mkdir()
    (overlay / "marker").write_text("cache", encoding="utf-8")
    command = verifier_module.build_l1_bwrap_command(
        None, lean_bin=None, project_dir=project, memory="8g", pids_limit=64, use_systemd_scope=False,
        lake_args=["sh", "-c", "true"], overlays=(overlay,), writable=(scratch,),
    )
    mounts = []
    for index, flag in enumerate(command):
        if flag in ("--bind", "--ro-bind") and command[index + 1] in {str(overlay), str(scratch)}:
            mounts.extend(command[index:index + 3])
    assert mounts == ["--ro-bind", str(overlay), str(overlay), "--bind", str(scratch), str(scratch)]
    prefix = ["bwrap", "--unshare-user", "--unshare-pid", "--clearenv", "--die-with-parent"]
    for path in ("/bin", "/usr", "/lib", "/lib64"):
        if Path(path).exists():
            prefix.extend(["--ro-bind", path, path])
    probe = subprocess.run([*prefix, "--", "/bin/sh", "-c", "exit 0"], capture_output=True, timeout=10)
    if probe.returncode:
        pytest.skip("bubblewrap user namespaces unavailable")
    subprocess.run([
        *prefix, *mounts, "--remount-ro", "/", "--", "/bin/sh", "-ec",
        'test "$(cat "$1/marker")" = cache; if (echo changed > "$1/marker"); then exit 1; fi; '
        'echo ok > "$2/probe"', "fixture", str(overlay), str(scratch),
    ], capture_output=True, check=True, timeout=10)
    assert (overlay / "marker").read_text(encoding="utf-8") == "cache"
    assert (scratch / "probe").read_text(encoding="utf-8") == "ok\n"


def test_diagnostic_path_redaction_preserves_lean_header():
    source = r"C:\Users\Alice\AppData\Local\Temp\tmpabcd\Proof.lean"
    project = r"C:\Users\Alice\proofmesh-project"
    diagnostic = (
        f"{source}:2:5: error: type mismatch\n"
        f"{project}\\lakefile.lean:1:1: info: local project\n"
    )
    redacted = Verifier._redact_diagnostic_paths(
        diagnostic,
        (
            (source, "Proof.lean"),
            (project, "<project>"),
            (r"C:\Users\Alice", "<home>"),
        ),
    )
    assert "Proof.lean:2:5: error: type mismatch" in redacted
    assert "<project>\\lakefile.lean:1:1: info" in redacted
    assert "Alice" not in redacted
    assert "tmpabcd" not in redacted
    assert Verifier._redact_diagnostic_paths("/tmp/Proof.lean", (("/", "<root>"),)) == "/tmp/Proof.lean"


def test_lean_verify_redacts_worker_paths_from_all_public_fields(tmp_path, monkeypatch):
    captured = {}

    def compile_fixture(command, *, output, **_options):
        source = str(command[-1])
        captured["source"] = source
        output.write(
            (
                f"{source}:2:5: error: type mismatch\n"
                f"{tmp_path}/lakefile.lean:1:1: info: local project\n"
            ).encode("utf-8")
        )
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    monkeypatch.setattr(verifier_module, "cgroup_v2_memory", lambda: None)
    verifier = Verifier(
        "lean",
        project_dir=tmp_path,
        l1_sandbox="none",
        unsafe_host_l1=True,
        compile_lock_path=tmp_path / "compiler.lock",
    )
    sig = "theorem demo : True"
    result = verifier.verify(f"{sig} := by\n  trivial\n", sig, allow_sorry=True)

    public_text = "\n".join([result.diagnostic, result.lean_error_digest, *result.errors])
    assert captured["source"] not in public_text
    assert str(tmp_path) not in public_text
    assert "Proof.lean:2:5: error: type mismatch" in public_text
    assert "<project>/lakefile.lean:1:1: info" in public_text
    assert result.compiler_checked


def test_redaction_handles_mixed_separators_windows_case_and_roots():
    source = r"C:\Users\Example\Temp\Private\Proof.lean"
    project = r"C:\Users\Example\Lean.Work"
    text = ("c:/USERS\\example/Temp\\Private/proof.LEAN:2:4: error: bad term\n"
            "C:/Users\\Example/Lean.Work\\lakefile.lean\n"
            "C:/Elsewhere/foo /bin/sh \\\\host\\share\\module")
    redacted = Verifier._redact_diagnostic_paths(
        text, [(r"C:\Users\Example", "<home>"), (project, "<project>"), (source, "Proof.lean"),
               ("/", "<root>"), ("C:\\", "<root>"), (r"\\host\share", "<root>")],
    )
    assert redacted == ("Proof.lean:2:4: error: bad term\n<project>\\lakefile.lean\n"
                        "C:/Elsewhere/foo /bin/sh \\\\host\\share\\module")


@pytest.fixture
def lean_verifier(tmp_path, monkeypatch):
    monkeypatch.setattr(verifier_module, "cgroup_v2_memory", lambda: None)
    return Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                    compile_lock_path=tmp_path / "compiler.lock")


def test_bwrap_redaction_preserves_source_evidence_and_audit_boundary(tmp_path, monkeypatch, lean_verifier):
    verifier = lean_verifier
    verifier.active_sandbox = "bwrap"
    verifier.use_systemd_scope = False
    sig = "theorem demo : True"
    source = f"{sig} := by\n  trivial\n"

    def compile_fixture(command, *, output, **options):
        assert command[-1] == "/tmp/proof.lean"
        output.write(f"{command[-1]}:{line}:5: error: type mismatch\n".encode())
        output.write(f"project {tmp_path}, home {options['temp_home']}\n".encode())
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    line = 2
    result = verifier.verify(source, sig)
    assert result.compiler_checked and result.execution_class == "LEAN_DIAG"
    assert result.counts_toward_job_outcome and not result.retryable
    assert result.diagnostic.startswith("Proof.lean:2:5: error: type mismatch")
    assert "/tmp/" not in result.diagnostic and str(tmp_path) not in str(result.receipt())
    line = source.count("\n") + 2  # appended audit is not evidence of a source error
    result = verifier.verify(source, sig)
    assert not result.compiler_checked


@pytest.mark.parametrize("built", [True, False])
def test_redaction_checks_direct_import_package_root_before_masking(tmp_path, monkeypatch, built, lean_verifier):
    package = tmp_path / ".lake" / "build" / "lib" / "lean"
    package.mkdir(parents=True)
    if built:
        (package / "Toy.olean").touch()
    missing = package / "Toy" / "Missing.olean"

    def compile_fixture(command, *, output, **_options):
        output.write(f"{command[-1]}:1:0: error: object file '{missing}' of module Toy.Missing does not exist\n".encode())
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    sig = "theorem demo : True"
    result = lean_verifier.verify(f"import Toy.Missing\n{sig} := by trivial\n", sig, allowed_imports=["Toy.Missing"])
    assert result.compiler_checked is built
    assert result.execution_class == ("LEAN_DIAG" if built else "ENV_FAULT")
    assert result.retryable is not built
    assert result.counts_toward_job_outcome is built
    assert str(tmp_path) not in str(result.receipt(provenance=True))
    assert "<project>" in result.diagnostic
    if not built:
        assert result.failure_stage == "dependency_load"


def test_redaction_precedes_compaction_and_digest(tmp_path, monkeypatch, lean_verifier):
    project = tmp_path / "private-project-identity"

    def compile_fixture(command, *, output, **_options):
        header = f"{command[-1]}:2:5: error: "
        detail = f"{project}/lakefile.lean"
        output.write((header + detail + "x" * (4090 - len(header) - len(detail)) + detail + "y" * 5000).encode())
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    lean_verifier.project_dir = project
    sig = "theorem demo : True"
    result = lean_verifier.verify(f"{sig} := by\n  trivial\n", sig)
    assert len(result.diagnostic) == 4096
    assert result.diagnostic.count("<project>") == 2
    assert "<project>" in result.lean_error_digest
    assert str(tmp_path) not in str(result.receipt())
    assert result.compiler_checked


def test_long_single_line_diagnostic_retains_the_source_error(monkeypatch, lean_verifier):
    def compile_fixture(command, *, output, **_options):
        output.write(f"{command[-1]}:2:5: error: type mismatch ".encode())
        output.write(b"x" * (verifier_module.MAX_BENCHMARK_LOG_BYTES + 1))
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_fixture)
    sig = "theorem demo : True"
    result = lean_verifier.verify(f"{sig} := by\n  trivial\n", sig)
    assert result.compiler_checked and result.execution_class == "LEAN_DIAG"
    assert result.diagnostic.startswith("Proof.lean:2:5: error: type mismatch")
    assert len(result.diagnostic) == 4096


@pytest.mark.parametrize("sandbox", ["none", "bwrap"])
def test_expired_compile_deadline_never_echoes_the_command(lean_verifier, sandbox, monkeypatch):
    import threading

    lean_verifier.active_sandbox = sandbox
    lean_verifier.use_systemd_scope = False
    monkeypatch.setattr(subprocess, "Popen", lambda *_args, **_kwargs: pytest.fail("expired process launched"))
    sig = "theorem demo : True"
    with verifier_module.compile_lease(threading.Event(), remaining_seconds=0):
        result = lean_verifier.verify(f"{sig} := by trivial\n", sig)
    assert result.execution_class == "RESOURCE_LIMIT"
    assert result.retryable and not result.counts_toward_job_outcome and not result.compiler_checked
    assert result.errors == [result.diagnostic] == [result.lean_error_digest]
    assert "timeout" in result.diagnostic.lower()
    for private in ("Proof.lean", "proof.lean", "lake", "bwrap", str(lean_verifier.project_dir)):
        assert private not in str(result.receipt(provenance=True))


def test_environment_probe_timeout_exception_omits_argv(lean_verifier):
    import threading

    with verifier_module.compile_lease(threading.Event(), remaining_seconds=0):
        with pytest.raises(subprocess.TimeoutExpired) as caught:
            lean_verifier.check_environment()
    assert "timed out" in str(caught.value)
    assert caught.value.cmd == "compiler"
    assert "Proof.lean" not in repr(caught.value)


def test_running_compiler_timeout_exception_omits_argv(tmp_path):
    command = [sys.executable, "-I", "-S", "-c", "import time; time.sleep(30)", str(tmp_path / "private.lean")]
    with tempfile.TemporaryFile() as output, pytest.raises(subprocess.TimeoutExpired) as caught:
        verifier_module.run_compiler(command, output=output, cwd=tmp_path, timeout=0.1, local=True)
    assert caught.value.cmd == "compiler"
    assert str(tmp_path) not in repr(caught.value)


@pytest.mark.parametrize(("exception", "expected"), [
    (lambda cmd: subprocess.TimeoutExpired(cmd, 5, output=b"private-output"), "RESOURCE_LIMIT"),
    (lambda cmd: FileNotFoundError(2, "private-output", cmd[-1]), "ENV_FAULT"),
    (lambda cmd: PermissionError(13, "private-output", cmd[-1]), "ENV_FAULT"),
    (lambda cmd: verifier_module.VerificationCancelled("private-output"), "TRANSPORT"),
])
def test_launch_failures_only_publish_safe_categories(lean_verifier, monkeypatch, exception, expected):
    def fail(command, **_options):
        raise exception(["private-launcher", *command])

    monkeypatch.setattr(verifier_module, "run_compiler", fail)
    sig = "theorem demo : True"
    result = lean_verifier.verify(f"{sig} := by trivial\n", sig)
    assert result.execution_class == expected
    assert result.retryable and not result.counts_toward_job_outcome
    assert not result.compiler_checked
    assert result.errors == [result.diagnostic] == [result.lean_error_digest]
    for private in ("private-output", "private-launcher", "Proof.lean", str(lean_verifier.project_dir)):
        assert private not in str(result.receipt(provenance=True))


def test_toolkit_exception_never_echoes_its_command_or_stderr(lean_verifier, monkeypatch):
    def fail(path, **_options):
        raise subprocess.CalledProcessError(1, ["private-toolkit", str(path)], stderr=f"failure in {path}")

    monkeypatch.setattr(verifier_module, "run_toolkit_guards", fail)
    sig = "theorem Conjectures.Demo.Sample : True"
    result = lean_verifier.preflight(f"{sig} := by trivial\n", sig, target_module="Conjectures.Demo.Sample")
    assert result.execution_class == "ENV_FAULT" and result.retryable
    assert result.diagnostic == "Toolkit preflight did not complete"
    assert "Proof.lean" not in str(result.receipt(provenance=True))


def test_admission_url_tier_and_digest_contracts():
    validate_host_url("https://host.example/api", secure_for="admission")
    validate_host_url("http://127.0.0.1:8765", secure_for="admission")
    with pytest.raises(ValueError):
        validate_host_url("ftp://host.example")
    with pytest.raises(ValueError):
        validate_host_url("http://host.example/api", secure_for="admission")

    assert normalize_tier("basic") == "basic"
    assert normalize_tier("heavy") == "heavy"
    with pytest.raises(PermissionError):
        normalize_tier("ultra")

    assert len(digest(b"proofmesh")) == 64
    assert fingerprint({"lean_toolchain": "v4.36.0", "tier": "basic"}) == fingerprint(
        {"tier": "basic", "lean_toolchain": "v4.36.0"}
    )


def test_extra_lean_path_dirs_windows_separator(tmp_path):
    a, b = tmp_path / "a", tmp_path / "b"
    a.mkdir()
    b.mkdir()
    raw = f'"{a}"; {b};relative;.'
    assert local_config.extra_lean_path_dirs({"PROOFMESH_EXTRA_PATH": raw}, sep=";") == [str(a), str(b)]


def test_extra_lean_path_dirs_dedup_and_relative(tmp_path):
    a = tmp_path / "a"
    a.mkdir()
    raw = os.pathsep.join([str(a), str(a), "rel", "a/b", ""])
    assert local_config.extra_lean_path_dirs({"PROOFMESH_EXTRA_PATH": raw}) == [str(a)]


def test_build_lean_env_windows_adds_git_when_include_git_false(monkeypatch, tmp_path):
    git_dir = tmp_path / "git" / "cmd"
    git_dir.mkdir(parents=True)
    git = git_dir / ("git.exe" if sys.platform == "win32" else "git")
    git.write_text("")
    if sys.platform != "win32":
        git.chmod(0o755)
    monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    env = local_config.build_lean_env(
        base_env={"PATH": str(git_dir), "SYSTEMROOT": str(tmp_path / "win")})
    assert any(os.path.normcase(entry) == os.path.normcase(str(git_dir))
               for entry in env["PATH"].split(os.pathsep))


def test_build_lean_env_posix_omits_git_without_include_git(monkeypatch, tmp_path):
    git_dir = tmp_path / "git" / "cmd"
    git_dir.mkdir(parents=True)
    git = git_dir / ("git.exe" if sys.platform == "win32" else "git")
    git.write_text("")
    if sys.platform != "win32":
        git.chmod(0o755)
    monkeypatch.setattr(local_config, "_is_windows", lambda: False)
    env = local_config.build_lean_env(base_env={"PATH": str(git_dir)})
    assert all(os.path.normcase(entry) != os.path.normcase(str(git_dir))
               for entry in env["PATH"].split(os.pathsep))


def test_build_lean_env_extra_path_default_isolated(tmp_path):
    tools = tmp_path / "tools"
    tools.mkdir()
    base_env = {"PATH": "", "PROOFMESH_EXTRA_PATH": str(tools)}
    assert all(os.path.normcase(entry) != os.path.normcase(str(tools))
               for entry in local_config.build_lean_env(base_env=base_env)["PATH"].split(os.pathsep))
    env = local_config.build_lean_env(base_env=base_env, include_extra=True)
    assert str(tools) in env["PATH"].split(os.pathsep)


def test_build_lean_env_extra_path_after_lean_bin(tmp_path):
    tools = tmp_path / "tools"
    tools.mkdir()
    lean_bin = tmp_path / "lean" / "bin"
    lean_bin.mkdir(parents=True)
    env = local_config.build_lean_env(
        str(lean_bin), base_env={"PATH": "", "PROOFMESH_EXTRA_PATH": str(tools)}, include_extra=True)
    entries = [os.path.normcase(entry) for entry in env["PATH"].split(os.pathsep)]
    assert entries[0] == os.path.normcase(str(lean_bin))
    assert entries.index(os.path.normcase(str(tools))) > 0


def test_build_lean_env_missing_git_is_not_fatal(monkeypatch, tmp_path):
    monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    empty = tmp_path / "empty"
    empty.mkdir()
    env = local_config.build_lean_env(base_env={"PATH": str(empty), "SYSTEMROOT": str(tmp_path / "win")})
    assert "PATH" in env


@pytest.mark.parametrize("include_git", [False, True])
@pytest.mark.parametrize("entry", [".", "relative", "absolute_cwd"])
def test_windows_path_does_not_promote_relative_or_current_git(tmp_path, monkeypatch, include_git, entry):
    # Exercise the native filesystem search on Windows and the Windows
    # environment policy with native executable names on POSIX.
    if sys.platform != "win32":
        monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    work = tmp_path / "checkout"
    (work / "relative").mkdir(parents=True)
    monkeypatch.chdir(work)
    directory = work / "relative" if entry == "relative" else work
    git = directory / ("git.exe" if sys.platform == "win32" else "git")
    git.touch()
    git.chmod(0o755)
    search = str(work) if entry == "absolute_cwd" else entry
    root = tmp_path / "Windows"
    lean = tmp_path / "Lean" / "bin"
    env = local_config.build_lean_env(
        lean, base_env={"SYSTEMROOT": str(root), "PATH": search}, include_git=include_git)
    assert env["PATH"].split(os.pathsep) == [str(lean), str(root / "System32"), str(root)]


def test_windows_git_search_skips_untrusted_candidates_and_preserves_tool_order(tmp_path, monkeypatch):
    if sys.platform != "win32":
        monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    work, root, lean, git, extra = (tmp_path / name for name in ("work", "win", "lean", "git bin", "tools"))
    for directory in (work, work / "relative", git, extra):
        directory.mkdir()
    monkeypatch.chdir(work)
    for directory in (work, work / "relative", git):
        candidate = directory / ("git.exe" if sys.platform == "win32" else "git")
        candidate.touch()
        candidate.chmod(0o755)
    host = {"SYSTEMROOT": str(root), "PATH": os.pathsep.join(("", "relative", str(work), str(git))),
            "PROOFMESH_EXTRA_PATH": os.pathsep.join((str(extra), str(git), str(lean), "bad\0dir"))}
    env = local_config.build_lean_env(lean, base_env=host, include_extra=True)
    assert env["PATH"].split(os.pathsep) == [
        str(lean), str(root / "System32"), str(root), str(git), str(extra),
    ]


def test_windows_git_search_does_not_accept_directories_or_scripts(tmp_path, monkeypatch):
    if sys.platform != "win32":
        monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "git.cmd").touch()
    (bin_dir / "git.exe").mkdir()
    (bin_dir / "git").mkdir()
    env = local_config.build_lean_env(base_env={"PATH": str(bin_dir), "SYSTEMROOT": str(tmp_path / "win")})
    assert str(bin_dir) not in env["PATH"].split(os.pathsep)


def test_local_toolkit_extras_stay_out_of_leased_verification(tmp_path, monkeypatch):
    import threading

    tools = tmp_path / "tools"
    tools.mkdir()
    monkeypatch.setenv("PROOFMESH_EXTRA_PATH", str(tools))
    seen = []

    def capture(cmd, **opts):
        seen.append(opts["env"]["PATH"].split(os.pathsep))
        return subprocess.CompletedProcess(cmd, 0)

    def check(**opts):
        return verifier_module.run_toolkit_guards(
            tmp_path / "Proof.lean", module="Toy", rel_path="Toy.lean",
            toolkit_dir=tmp_path, goldbach_repo=tmp_path, **opts)

    monkeypatch.setattr(subprocess, "run", capture)
    check()
    assert str(tools) in seen[0]

    def leased(_cmd, **opts):
        assert "env" not in opts and not opts.get("include_extra")
        seen.append(local_config.build_lean_env()["PATH"].split(os.pathsep))
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", leased)
    with verifier_module.compile_lease(threading.Event()):
        check()
    assert len(seen) == 2 and str(tools) not in seen[1]


def test_git_discovery_requires_the_native_executable_and_ignores_cwd_aliases(tmp_path, monkeypatch):
    from types import SimpleNamespace

    monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    monkeypatch.setattr(local_config, "sys", SimpleNamespace(platform="win32"))
    checkout = tmp_path / "checkout"
    checkout.mkdir()
    monkeypatch.chdir(checkout)
    bad, good = tmp_path / "bad", tmp_path / "good"
    for directory, name in [(checkout, "git.exe"), (bad, "git.cmd"), (good, "git.exe")]:
        directory.mkdir(exist_ok=True)
        candidate = directory / name
        candidate.touch()
        candidate.chmod(0o755)
    host = {
        "PATH": os.pathsep.join((str(checkout / ".." / "checkout"), str(bad), str(good))),
        "SYSTEMROOT": str(tmp_path / "Windows"), "PATHEXT": ".CMD;.EXE",
    }
    entries = local_config.build_lean_env(base_env=host)["PATH"].split(os.pathsep)
    assert entries[-1] == str(good)
    assert not any(Path(entry).resolve() in (checkout, bad) for entry in entries)


def test_relative_lake_next_to_git_cannot_reintroduce_the_untrusted_parent(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    tools = tmp_path / "relative"
    tools.mkdir()
    for name in ("lake", "git"):
        exe = tools / (name + ".exe" if sys.platform == "win32" else name)
        exe.touch()
        exe.chmod(0o755)
    host = {"PATH": "relative", "SYSTEMROOT": str(tmp_path / "Windows")}
    assert local_config.discover_local_verifier_env(env=host, home=tmp_path)["lean_bin"] is None
    env = local_config.build_lean_env(base_env=host, include_git=True)
    assert str(tools) not in env["PATH"].split(os.pathsep)


# --- #763 Lake thread budget & bounded single-thread retry regressions ---
import pytest

from proofmesh import verifier


FAILURE = b"lean::exception: failed to create thread: Resource temporarily unavailable\n"


@pytest.mark.parametrize("second_ok", [True, False])
def test_thread_exhaustion_retries_once_in_original_slot(tmp_path, monkeypatch, second_ok):
    calls = []

    def compiler(command, *, output, **options):
        calls.append((command[command.index("-j") + 1], options["threads"], options["timeout"]))
        if len(calls) == 2 and second_ok:
            assert options["deadline"] <= started + calls[0][2] + 1
            output.write(f'"{verifier.LEAN_START_MARKER}" : String\n'.encode())
            return 0, None
        output.write(b"libc++abi: terminating due to uncaught exception of type " + FAILURE)
        return 134, None

    monkeypatch.setattr(verifier, "run_compiler", compiler)
    monkeypatch.setattr(verifier, "cgroup_v2_cores", lambda: 12)
    monkeypatch.setattr(verifier, "cgroup_v2_memory", lambda: None)
    worker = verifier.Verifier("lean", project_dir=tmp_path, max_concurrency=1, l1_sandbox="none", unsafe_host_l1=True,
                               compile_lock_path=tmp_path / "lock")
    started = verifier.time.monotonic()
    sig = "theorem demo : True"
    result = worker.verify(f"{sig} := by trivial\n", sig, allow_sorry=True)
    assert [call[:2] for call in calls] == [("12", 12), ("1", 1)]
    assert 0 < calls[1][2] <= calls[0][2]
    assert result.resource_limits["threads"] == 1
    assert result.resource_limits["initial_threads"] == 12
    assert result.ok == second_ok
    if not second_ok:
        assert not result.compiler_checked
        assert not result.counts_toward_job_outcome
        assert result.execution_class == "RESOURCE_LIMIT" and result.retryable
    assert worker.l1_pids_limit == 256


@pytest.mark.parametrize("cores,source_error", [(1, False), (12, True)])
def test_no_thread_retry_for_one_thread_or_source_errors(tmp_path, monkeypatch, cores, source_error):
    calls = []

    def compiler(command, *, output, **options):
        calls.append(command)
        if source_error:
            output.write(f"{command[-1]}:1:5: error: ".encode())
        output.write(FAILURE)
        return (1 if source_error else 134), None

    monkeypatch.setattr(verifier, "run_compiler", compiler)
    monkeypatch.setattr(verifier, "cgroup_v2_cores", lambda: cores)
    worker = verifier.Verifier("lean", project_dir=tmp_path, max_concurrency=1, l1_sandbox="none", unsafe_host_l1=True,
                               compile_lock_path=tmp_path / "lock")
    sig = "theorem demo : True"
    result = worker.verify(f"{sig} := by trivial\n", sig, allow_sorry=True)
    assert len(calls) == 1 and not result.ok
    assert result.compiler_checked == source_error


def test_lake_thread_environment(tmp_path, monkeypatch):
    import sys

    monkeypatch.setenv("LEAN_NUM_THREADS", "99")
    command = [sys.executable, "-c", "import os; print(os.environ['LEAN_NUM_THREADS'])"]
    with (tmp_path / "log").open("w+b") as output:
        code, _ = verifier.run_compiler(command, output=output, cwd=tmp_path, timeout=10, local=True, threads=3)
        assert code == 0
        output.seek(0)
        assert output.read().strip() == b"3"


def test_bwrap_thread_environment(tmp_path):
    command = verifier.build_l1_bwrap_command(tmp_path / "Proof.lean", lean_bin=None, project_dir=tmp_path,
                                              memory="8g", pids_limit=64, lean_options=["-j", "3"])
    index = command.index("LEAN_NUM_THREADS")
    assert command[index - 1:index + 2] == ["--setenv", "LEAN_NUM_THREADS", "3"]


def test_thread_failure_counters(tmp_path, monkeypatch):
    monkeypatch.setattr(verifier, "cgroup_v2_dir", lambda: tmp_path)
    (tmp_path / "pids.current").write_text("31")
    (tmp_path / "pids.max").write_text("32")
    snapshot = verifier._thread_failure_limits()
    assert snapshot["pids_current"] == 31 and snapshot["pids_max"] == 32
    (tmp_path / "pids.max").write_text("max")
    assert "pids_max" not in verifier._thread_failure_limits()


def test_commented_theorem_does_not_satisfy_require_theorem():
    source = "/- nested /- note -/\ntheorem sample : True := by trivial\n-/"
    result = check_lean_source(source, require_theorem=True)
    assert not result.ok
    assert result.theorem_count == 0
    assert any("no theorem declaration" in err for err in result.errors)


def test_visible_theorem_after_comment_is_still_counted():
    source = "/- commented\ntheorem fake : True := by trivial\n-/\ntheorem real : True := by trivial\n"
    result = check_lean_source(source, require_theorem=True)
    assert result.ok
    assert result.theorem_count == 1
