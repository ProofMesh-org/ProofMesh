"""Core unit tests for the static guard, mock Verifier, admission helpers, and toolchain."""

from __future__ import annotations

import pytest

from proofmesh.admission import digest, fingerprint, normalize_tier, validate_host_url
from proofmesh.guard import check_lean_source
from proofmesh.verifier import Verifier


def test_guard_accepts_clean_proof_and_rejects_forbidden_constructs():
    clean = "import Mathlib\ntheorem goal : True := by trivial\n"
    assert check_lean_source(clean, allowed_imports={"Mathlib"}).ok

    assert not check_lean_source("theorem goal : True := by sorry\n").ok
    assert check_lean_source("theorem goal : True := by sorry\n", allow_sorry=True).ok
    assert not check_lean_source("axiom bad : False\ntheorem goal : True := by trivial\n").ok
    assert not check_lean_source("theorem goal : True := by\n  native_decide\n").ok
    assert not check_lean_source("import Custom.Unapproved\ntheorem goal : True := by trivial\n", allowed_imports=set()).ok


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
