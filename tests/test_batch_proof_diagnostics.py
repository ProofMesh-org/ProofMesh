import pytest
from pathlib import Path
from proofmesh.guard import check_lean_source
from proofmesh.merger import obligation, diagnostic_locations


def test_community_import_limit_and_override():
    imports = {f'Conjectures.Demo.Mod{i}' for i in range(33)}
    source = '\n'.join(f'import {name}' for name in sorted(imports)) + '\ntheorem test : True := by trivial'
    assert not check_lean_source(source, allowed_imports=imports).ok
    assert check_lean_source(source, allowed_imports=imports, max_community_imports=33).ok
    with pytest.raises(ValueError):
        check_lean_source(source, max_community_imports=True)


def test_fragment_lines_are_mapped_without_changing_source():
    kwargs = dict(name='Conjectures.Demo.Map', statement='True', imports=['Mathlib'],
                  body='by\n  exact helper', helpers='theorem helper : True := by\n  trivial',
                  shared_prelude='open Nat\n-- shared')
    spans = {}
    source, sig = obligation(**kwargs, source_map=spans)
    assert (source, sig) == obligation(**kwargs)
    lines = source.splitlines()
    for key, first in [('helpers','theorem helper'), ('proof_body','by'), ('shared_prelude','open Nat')]:
        assert lines[spans[key]['start_line'] - 1].lstrip().startswith(first)
    line = spans['proof_body']['start_line'] + 1
    result = diagnostic_locations(f'Main.lean:{line}:5: error: mismatch', spans)
    assert result == [dict(section='proof_body',line=2,column=3,generated_line=line,generated_column=5)]
    assert diagnostic_locations('Main.lean:1:1: error: header', spans) == []


def test_only_compiled_unit_and_original_columns():
    helpers = "@[simp] theorem exampleHelper : True := by bad"
    original = "by have h : True := sorry; exact bad"
    glue = original.replace("sorry", "micro_" + "a" * 32 + "_1")
    spans = {}
    source, _ = obligation("demo", "True", [], glue, helpers=helpers, source_map=spans)
    file = r"C:\tmp\Proof.lean"
    for section, fragment in [('helpers', helpers), ('proof_body', original)]:
        line = spans[section]['start_line']
        col = source.splitlines()[line - 1].index('bad')
        messages = f"Other.lean:{line}:{col}: error\n{file}:{line}:{col}: error"
        result = diagnostic_locations(messages, spans, source_files=[file], originals={section: fragment},
                                      generated_source=source)
        assert len(result) == 1 and result[0]['column'] == fragment.index('bad')
    assert diagnostic_locations(f"{file}:{line}:0: error", spans, source_files=[file])[0]['column'] == 0


def test_member_receives_raw_compiler_path_and_mapped_location(tmp_path, monkeypatch):
    from contextlib import closing
    from proofmesh import verifier
    from proofmesh.db import ProofMeshDB
    from proofmesh.service import ProofMeshService

    with closing(ProofMeshDB(tmp_path / "test.db")) as db:
        monkeypatch.setattr(verifier.Verifier, "resolve_compile_sandbox", lambda self: "docker")
        svc = ProofMeshService(db, verifier.Verifier("lean", l1_sandbox="docker", l1_image="test-image"))
        with monkeypatch.context() as setup:
            setup.setattr(svc.verifier, "_compile", lambda *args, **kwargs: ([], True, None))
            svc.create_task("Conjectures.Demo.Map", "True", root_node_id="root")
            svc.claim_node("root", "alice", model_id="gpt-5.4")
        raw = {}
        def compiler(cmd, *, output, **kwargs):
            assert cmd[:3] == ["lake", "env", "lean"] and kwargs["local"] is True
            source = Path(cmd[-1])
            line = next(i for i, text in enumerate(source.read_text().splitlines(), 1) if "badTerm" in text)
            raw["text"] = f"{source}:{line}:8: error: unknown identifier"
            output.write(raw["text"].encode())
            return 1, None
        monkeypatch.setattr(verifier, "run_compiler", compiler)
        result = svc.verify_draft("root", "alice", "by\n  exact badTerm")
        assert result["diagnostic"] == result["lean_error_digest"] == raw["text"]
        assert result["errors"] == [raw["text"]]
        assert result["diagnostic_locations"][0]["section"] == "proof_body"
        assert result["diagnostic_locations"][0]["line"] == 2
