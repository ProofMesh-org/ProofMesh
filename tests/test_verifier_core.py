"""Core unit tests for the static guard, mock Verifier, admission helpers, and toolchain."""

from __future__ import annotations

import signal

import pytest

import proofmesh.verifier as verifier_module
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
