import os
import shutil
import subprocess

import pytest

from proofmesh import goldbach_sources as packaging
from proofmesh import guard
from proofmesh.verifier_contract import prepare_source


TARGET = "lean/Conjectures/Demo/Bundle.lean"
MODULE = "Conjectures.Demo.Bundle"


def merged_source(padding=500):
    # Mirror the historical merger including its private root contract, per-node
    # helper scopes, public child theorems and final frozen-signature check.
    blocks = [
        "import Init\nsection\nnamespace ProofMesh.Shared\n/- licensing -/\nend ProofMesh.Shared\nend\n",
        "section\nprivate abbrev proofMeshRootFrozenContract : Prop :=\n  True\nend\n",
    ]
    for name, body in (("first", "True.intro"), ("second", "ProofMesh.Node_first.goal")):
        blocks.append(
            f"section\nnamespace ProofMesh.Node_{name}\n"
            f"private abbrev proofMeshFrozenType : Prop :=\n  True\nsection ProofMeshHelpers\n"
            f"/- /- nested -/\nend ProofMesh.Node_{name}\nend\n\n{'α' * padding}\n-/\n"
            f"theorem goal : True :=\n  {body}\nend ProofMeshHelpers\n"
            f"example : proofMeshFrozenType := @goal\nend ProofMesh.Node_{name}\nend\n"
        )
    blocks.extend([f"section\ntheorem {MODULE} : True :=\n  ProofMesh.Node_second.goal\nend\n",
                   f"example : proofMeshRootFrozenContract := @{MODULE}\n"])
    return "\n".join(blocks)


@pytest.mark.parametrize("fmt", ["source", "lean", "kproof"])
def test_small_artifact_is_verbatim(monkeypatch, fmt):
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 6)
    source = "αβ\r\n"
    assert packaging.submission_sources(TARGET, source, fmt) == {TARGET: source.encode()}


def test_real_limits_and_multibyte_source():
    source = merged_source(padding=60_000)
    bundle = packaging.submission_sources(TARGET, source, "source")
    assert list(bundle) == [TARGET[:-5] + "/Part1.lean", TARGET[:-5] + "/Part2.lean", TARGET]
    assert max(map(len, bundle.values())) <= 128 * 1024
    assert b"proofMeshRootFrozenContract" in bundle[TARGET]
    assert b"/- licensing -/" in bundle[TARGET]
    assert sum(payload.count("α".encode()) for payload in bundle.values()) == 120_000
    assert packaging.submission_sources(TARGET, source, "source") == bundle
    assert packaging.submission_sources(TARGET, source, "kproof") == {TARGET: source.encode()}
    source = merged_source(padding=600_000)
    with pytest.raises(ValueError, match="KProof"):
        packaging.submission_sources(TARGET, source, "kproof")


@pytest.mark.parametrize("universe_contract", [False, True])
def test_compile_split_modules(tmp_path, monkeypatch, universe_contract):
    lean = shutil.which("lean")
    if not lean or subprocess.run([lean, "--version"], capture_output=True).returncode:
        pytest.skip("requires a configured Lean toolchain")
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 1600)
    source = merged_source()
    if universe_contract:
        source = source.replace("proofMeshRootFrozenContract : Prop :=\n  True",
                                "proofMeshRootFrozenContract (witness : (\n  True\n) → True := fun _ => True.intro) : Prop :=\n"
                                "  (fun {p : Prop} (_ : p → True) => p) witness")
    bundle = packaging.submission_sources(TARGET, source, "lean")
    assert len(bundle) == 3
    lean_root = tmp_path / "lean"
    for path, payload in bundle.items():
        source_file = tmp_path / path
        source_file.parent.mkdir(parents=True, exist_ok=True)
        source_file.write_bytes(payload)
        relative = source_file.relative_to(lean_root)
        subprocess.run([lean, "-o", str(relative.with_suffix(".olean")), str(relative)], cwd=lean_root,
                       env={**os.environ, "LEAN_PATH": str(lean_root)}, check=True, capture_output=True)


@pytest.mark.parametrize(("change", "diagnostic"), [
    (lambda source: source.replace("/- licensing -/", "private def localOnly := 0"), "shared prelude"),
    (lambda source: source.replace("end ProofMesh.Node_first\nend\n\nsection", "end\n\nsection"), "canonical"),
    (lambda source: source.replace("private abbrev proofMeshRootFrozenContract", "abbrev contract"), "canonical"),
    (lambda source: source.replace("True.intro", "True.intro\n  /-"), "canonical"),
    (lambda source: source.replace("  True.intro", "  /-" + "w" * 1600 + "-/ True.intro"), "individual"),
    (lambda source: source.replace("  ProofMesh.Node_second.goal", "  /-" + "w" * 1600 + "-/ True.intro"), "root proof"),
])
def test_reject_unsupported_oversized_source(monkeypatch, change, diagnostic):
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 1600)
    with pytest.raises(ValueError, match=diagnostic):
        packaging.submission_sources(TARGET, change(merged_source()), "source")


def test_bundle_limits_include_generated_imports(monkeypatch):
    source = merged_source()
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 1600)
    monkeypatch.setattr(packaging, "MAX_BUNDLE_FILES", 2)
    with pytest.raises(ValueError, match="file count"):
        packaging.submission_sources(TARGET, source, "source")
    monkeypatch.setattr(packaging, "MAX_BUNDLE_FILES", 64)
    monkeypatch.setattr(packaging, "MAX_BUNDLE_BYTES", len(source.encode()))
    with pytest.raises(ValueError, match="total byte limit"):
        packaging.submission_sources(TARGET, source, "source")


@pytest.mark.parametrize("target", ["/lean/X.lean", "lean/../X.lean", "lean/X\\Y.lean", "lean/X.olean"])
def test_invalid_destination(target):
    with pytest.raises(ValueError, match="destination"):
        packaging.submission_sources(target, "x", "source")


def test_named_merge_and_final_verification_keep_all_original_guards(monkeypatch):
    monkeypatch.setattr(guard, "MAX_SOURCE_FILE_BYTES", 1600)
    monkeypatch.setattr(guard, "MAX_PROOF_BYTES", 1600)
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 1600)
    source = merged_source()
    signature = f"theorem {MODULE} : True"
    strict = dict(target_module=MODULE, allowed_imports={"Init"}, forbid_global_simp=True)
    assert guard.check_lean_source(source, **strict).ok  # Host final merge
    for l2, expected_signature in ((True, signature), (False, None)):  # L2 and final AXIOMS
        returned, result, errors = prepare_source(source, expected_signature, False, MODULE, ["Init"], l2, MODULE)
        assert returned == source and result.ok and not errors
        assert result.imports == ["Init"]
    assert not guard.check_lean_source(source, **strict, single_file=True).ok  # KProof export
    assert not prepare_source(source, signature, False, MODULE, ["Init"], False, MODULE)[1].ok  # L1
    assert not prepare_source(source, signature, True, MODULE, ["Init"], False, None)[1].ok  # template
    assert not prepare_source(source, signature, False, "Conjectures.Demo.Other", ["Init"], True, None)[1].ok
    assert not prepare_source(source, signature, False, None, ["Init"], True, None)[1].ok
    assert prepare_source(source, signature, False, MODULE, [], True, MODULE)[2] == ["line 1: import Init is not allowed"]
    assert "expected exactly one frozen theorem signature" in prepare_source(
        source, signature + "False", False, MODULE, ["Init"], True, MODULE)[2]
    assert any("sorry" in e for e in guard.check_lean_source(source.replace("True.intro", "sorry"), **strict).errors)


def test_final_guard_enforces_aggregate_budget_before_parsing(monkeypatch):
    source = merged_source()
    monkeypatch.setattr(guard, "MAX_SOURCE_FILE_BYTES", 1600)
    monkeypatch.setattr(guard, "MAX_PROOF_BYTES", 1600)
    monkeypatch.setattr(packaging, "MAX_SOURCE_FILE_BYTES", 1600)
    monkeypatch.setattr(packaging, "MAX_BUNDLE_BYTES", len(source.encode()) - 1)
    monkeypatch.setattr(packaging, "_merge_sections", lambda *_: pytest.fail("parsed over-budget proof"))
    monkeypatch.setattr(guard, "visible_source", lambda *_: pytest.fail("scanned over-budget proof"))
    assert prepare_source(source, None, False, MODULE, ["Init"], True, MODULE)[2] == [
        "Goldbach source bundle exceeds the total byte limit"]


def test_v2_file_boundary_and_unsplittable_merge():
    limit = 128 * 1024
    raw = "α" * (limit // 2)
    assert packaging.submission_sources(TARGET, raw, "source") == {TARGET: raw.encode()}
    assert packaging.MAX_BUNDLE_FILES == 128
    assert packaging.MAX_BUNDLE_BYTES == 16 * 1024 * 1024
    source = merged_source(padding=limit // 2)
    assert len(source.encode()) < guard.MAX_PROOF_BYTES
    _, result, errors = prepare_source(source, None, False, MODULE, ["Init"], True, MODULE)
    assert not result.ok and "individual proof node" in errors[0]
