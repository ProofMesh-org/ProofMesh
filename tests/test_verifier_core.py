"""Core unit tests for the static guard, mock Verifier, admission helpers, and toolchain."""

from __future__ import annotations

import os
import signal
import sys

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


def test_build_lean_env_windows_ignores_relative_git_lookup(monkeypatch, tmp_path):
    cwd = tmp_path / "cwd"
    cwd.mkdir()
    git_dir = tmp_path / "git" / "cmd"
    git_dir.mkdir(parents=True)
    for directory in (cwd, git_dir):
        git = directory / ("git.exe" if sys.platform == "win32" else "git")
        git.write_text("")
        if sys.platform != "win32":
            git.chmod(0o755)
    monkeypatch.chdir(cwd)
    monkeypatch.setattr(local_config, "_is_windows", lambda: True)
    env = local_config.build_lean_env(
        base_env={"PATH": f".{os.pathsep}{git_dir}", "SYSTEMROOT": str(tmp_path / "win")})
    entries = [os.path.normcase(entry) for entry in env["PATH"].split(os.pathsep)]
    assert os.path.normcase(str(cwd)) not in entries
    assert os.path.normcase(str(git_dir)) in entries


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
