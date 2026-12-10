import argparse
import subprocess
from pathlib import Path

import pytest

from proofmesh import benchmark, cli, verifier as proofmesh_verifier
from proofmesh.verifier import Verifier


def test_registry_export_and_integrity(tmp_path):
    destination = tmp_path / "task"
    assert cli.main(["benchmark", "export", "LONG-B", str(destination)]) == 0
    assert {p.name for p in destination.iterdir()} == {"task.md", "task.json"}
    exported = benchmark.read_json(destination / "task.json")
    assert "reference" not in exported and "contract" not in exported
    assert exported["input"]["profile"] == "public_regression"
    folder = tmp_path / "new" / "ANOTHER"
    folder.mkdir(parents=True)
    original, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    manifest["benchmark_id"] = folder.name
    for name in ("task.md", "contract.lean"):
        (folder / name).write_bytes((original / name).read_bytes())
    metadata = folder / "benchmark.json"
    benchmark.write_json(metadata, manifest)
    assert benchmark.dispatch(argparse.Namespace(action="list", registry=folder.parent))[0]["benchmark_id"] == folder.name
    (folder / "task.md").write_text("modified")
    with pytest.raises(ValueError, match="SHA256 mismatch"):
        benchmark.load(folder.parent, folder.name)
    manifest["schema_version"] = 99
    benchmark.write_json(metadata, manifest)
    with pytest.raises(ValueError, match="schema"):
        benchmark.load(folder.parent, folder.name)


def test_toolchain_mismatch(tmp_path, monkeypatch):
    monkeypatch.setattr(benchmark.shutil, "which", lambda *a, **kw: "/bin/lake")
    _, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    mathlib = manifest["toolchain"]["mathlib_commit"]
    (tmp_path / "lean-toolchain").write_text("leanprover/lean4:v4.36.0")
    benchmark.write_json(tmp_path / "lake-manifest.json",
                         {"packagesDir": ".lake/packages", "packages": [{"name": "mathlib", "rev": mathlib}]})

    def run(command, **_):
        stdout = {"rev-parse": mathlib, "status": "", "env": "Lean (version 4.35.0)"}[command[1]]
        return subprocess.CompletedProcess(command, 0, stdout, "")

    monkeypatch.setattr(benchmark.subprocess, "run", run)
    with pytest.raises(ValueError, match="Lean pin mismatch"):
        benchmark.probe(tmp_path, None, manifest["toolchain"])


@pytest.mark.parametrize(("code", "output", "status"), [
    (1, "Proof.lean:4:2: error: Unknown identifier", "COMPILE_FAILED"),
    (0, "'root' depends on axioms: [propext, extra]", "AUDIT_FAILED"),
    (0, "'other' does not depend on any axioms", "AUDIT_FAILED"),
    (124, "partial diagnostic", "TIMEOUT"),
    (137, "", "RESOURCE_LIMIT"),
    (-9, "", "RESOURCE_LIMIT"),
    (0, "'root' depends on axioms: [propext, Quot.sound]", "VERIFIED"),
])
def test_verifier_module_outcomes(code, output, status):
    observed = {}
    errors, _, _ = Verifier._module_result(output, code, None, ("root",), observed)
    assert observed["status"] == status
    assert observed["diagnostic"] == output
    assert bool(errors) == (status != "VERIFIED")


def test_compile_failure_keeps_partial_axiom_observations():
    diagnostic = ("Proof.lean:3:5: error: unsolved goals\n"
                  "'proved' depends on axioms: [propext]\n"
                  "'incomplete' depends on axioms: [sorryAx]\n"
                  "'repeated' does not depend on any axioms\n"
                  "'repeated' does not depend on any axioms\n")
    observed = {}
    errors, checked, _ = Verifier._module_result(
        diagnostic, 1, None, ("proved", "incomplete", "absent", "repeated"), observed)
    assert checked and observed["status"] == "COMPILE_FAILED"
    assert observed["axioms"] == {"proved": ["propext"], "incomplete": ["sorryAx"]}
    assert observed["axiom_report_issues"] == {
        "incomplete": "unapproved", "absent": "missing", "repeated": "ambiguous",
    }
    assert errors[0] == "Lean exited with code 1"


def test_module_timeout_preserves_output(monkeypatch):
    def timeout(command, *, output, **_):
        output.write(b"partial diagnostic")
        raise subprocess.TimeoutExpired(command, 1)

    monkeypatch.setattr("proofmesh.verifier.run_compiler", timeout)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro",
                                    declarations=["root"], allowed_imports=[])
    assert result["status"] == "TIMEOUT"
    assert result["diagnostic"] == "partial diagnostic"


def test_mock_isolation_budget_and_import(tmp_path):
    verifier = Verifier(backend="mock")
    summary = verifier.verify_module("theorem root : True := True.intro",
                                     declarations=["root"], allowed_imports=[])
    assert summary["status"] == "NOT_RUN" and not summary["compiler_checked"]
    ledger = tmp_path / "ledger"
    assert benchmark.reserve(ledger, 2)[0] == 1
    assert benchmark.reserve(ledger, 2)[0] == 2
    with pytest.raises(ValueError, match="budget exhausted"):
        benchmark.reserve(ledger, 2)
    data = tmp_path / "input.json"
    historical = dict(schema_version=1, origin="historical_external", benchmark_id="LONG-B",
                      candidate_sha256="a" * 64, log_sha256="b" * 64, status="COMPILE_FAILED",
                      exit_code=1, errors=2, budget={"attempts": 3}, verification_attempts=1)
    benchmark.write_json(data, [historical])
    archived = tmp_path / "archive.json"
    assert benchmark.main(["import-history", str(data), "--output", str(archived)]) == 0
    local = dict(historical, origin="local_lean", errors=1)
    benchmark.write_json(data, [local])
    comparison = benchmark.comparison(benchmark.compare([archived, data]), baseline_index=1)
    assert comparison["deltas"][0]["differences"] == {"errors": 1}
    assert [r["origin"] for r in comparison["records"]] == ["historical_external", "local_lean"]
    benchmark.write_json(data, [dict(local, origin="mock", status="STRICT_PASS", mathematical_target_passed=True)])
    with pytest.raises(ValueError, match="only real verifier"):
        benchmark.compare([data])


def test_candidate_identity_before_execution(tmp_path):
    folder, manifest, sha = benchmark.load(benchmark.REGISTRY, "LONG-B")
    candidate = tmp_path / "candidate.lean"
    candidate.write_bytes(b"theorem root : True := True.intro")
    args = argparse.Namespace(action="run", candidate=candidate, sha256="0" * 64)
    with pytest.raises(ValueError, match="submitted identity"):
        benchmark.evaluate(args, folder, manifest, sha)


def test_experiment_dag(tmp_path):
    config = tmp_path / "config.json"
    nodes = [{"id": "scalar"}, {"id": "operator", "depends_on": ["scalar"]}]
    benchmark.write_json(config, {"decomposition": {"strategy": "static", "nodes": nodes}})
    assert benchmark.experiment_config(config)["decomposition"]["nodes"] == nodes
    nodes[0]["depends_on"] = ["operator"]
    benchmark.write_json(config, {"decomposition": {"strategy": "static", "nodes": nodes}})
    with pytest.raises(ValueError, match="cycle"):
        benchmark.experiment_config(config)


def strict_history():
    _, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    roots = manifest["contract"]["roots"]
    return dict(schema_version=1, origin="historical_external", benchmark_id="LONG-B",
                status="STRICT_PASS", mathematical_target_passed=True, exit_code=0, errors=0,
                axioms={name: ["propext"] for name in roots}, verified_parts=roots,
                verification_attempts=2, budget={"attempts": 3},
                candidate_sha256="a" * 64, log_sha256="b" * 64)


def test_reject_central_history_counterexamples(tmp_path):
    data = tmp_path / "input.json"
    row = strict_history()
    row["axioms"][row["verified_parts"][0]].append("sorryAx")
    row.update(exit_code=1, verification_attempts=999)
    benchmark.write_json(data, row)
    output = tmp_path / "out.json"
    assert benchmark.main(["import-history", str(data), "--output", str(output)]) == 1
    assert not output.exists()
    row = strict_history()
    row["origin"] = "mock"
    del row["mathematical_target_passed"]
    benchmark.write_json(data, row)
    assert benchmark.main(["compare", str(data)]) == 1


@pytest.mark.parametrize(("invalid", "message"), [
    ({"exit_code": 1}, "successful compilation"),
    ({"verification_attempts": 999}, "outside budget"),
    ({"budget": {"attempts": 999}}, "exceeds benchmark budget"),
    ({"verified_parts": []}, "requires all benchmark roots"),
])
def test_reject_inconsistent_success(invalid, message):
    with pytest.raises(ValueError, match=message):
        benchmark.validate_record(dict(strict_history(), **invalid), benchmark.REGISTRY, None)


def test_reject_forbidden_axiom():
    row = strict_history()
    row["axioms"][row["verified_parts"][0]] = ["sorryAx"]
    with pytest.raises(ValueError, match="approved axiom reports"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)


def test_history_files_and_certification(tmp_path):
    candidate = b"-- documentation\n\ntheorem sample : True := True.intro -- body\n"
    row = strict_history()
    log = "".join(f"'{name}' depends on axioms: [propext]\n" for name in row["verified_parts"]).encode()
    row.update(**benchmark.source_counts(candidate), **{k: v for k, v in benchmark.diagnostic_counts(log.decode()).items()},
               candidate_sha256=benchmark.digest(candidate), log_sha256=benchmark.digest(log),
               evidence_files={"candidate": "candidate.lean", "log": "source.log"},
               evidence_level="verified", mathematical_success_certified=True)
    (tmp_path / "candidate.lean").write_bytes(candidate)
    (tmp_path / "source.log").write_bytes(log)
    claimed = benchmark.validate_record(row, benchmark.REGISTRY, None)
    checked = benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)
    assert (checked["candidate_lines"], checked["candidate_effective_lines"]) == (3, 1)
    assert claimed["evidence_level"] == "internally_consistent"
    assert checked["evidence_level"] == "files_checked"
    assert not claimed["mathematical_success_certified"] and not checked["mathematical_success_certified"]
    (tmp_path / "source.log").write_bytes(log + b"modified")
    with pytest.raises(ValueError, match="SHA256 mismatch"):
        benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)


def test_original_input_uses_allowlist(tmp_path):
    original, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    folder, assets = tmp_path / "registry" / "LONG-B", tmp_path / "private"
    folder.mkdir(parents=True)
    assets.mkdir()
    for spec in [manifest["task"], manifest["contract"]["checks"]]:
        (folder / spec["file"]).write_bytes((original / spec["file"]).read_bytes())
    for spec in manifest["original_inputs"]:
        content = spec["file"].encode()
        (assets / spec["file"]).write_bytes(content)
        spec["sha256"] = benchmark.digest(content)
    for name in (manifest["reference"]["file"], "old-candidate.lean", "failure.log"):
        (assets / name).write_bytes(b"private")
    benchmark.write_json(folder / "benchmark.json", manifest)
    command = ["--registry", str(folder.parent), "export", "LONG-B"]
    export = ["--input-profile", "original_input", "--assets", str(assets)]
    destination = tmp_path / "agent"
    assert benchmark.main([*command, str(destination), *export]) == 0
    expected = {spec["file"]: spec["sha256"] for spec in (manifest["task"], *manifest["original_inputs"])}
    assert {p.name for p in destination.iterdir()} == expected.keys() | {"task.json"}
    assert benchmark.read_json(destination / "task.json")["input"]["files"] == expected
    assert (destination / manifest["task"]["file"]).read_bytes() == (original / manifest["task"]["file"]).read_bytes()
    (assets / manifest["original_inputs"][0]["file"]).write_bytes(b"changed")
    invalid = tmp_path / "invalid"
    assert benchmark.main([*command, str(invalid), *export]) == 1
    assert not invalid.exists()


def test_run_identity_and_pending_slots(tmp_path):
    binding = {"manifest_sha256": "a", "budget": {"attempts": 3}, "experiment": {"seed": 1}, "policy_version": 1}
    identity = benchmark.bind_run(tmp_path, binding)
    assert benchmark.bind_run(tmp_path, binding) == identity
    for key in binding:
        with pytest.raises(ValueError, match="run identity changed"):
            benchmark.bind_run(tmp_path, dict(binding, **{key: "changed"}))
    assert benchmark.reserve(tmp_path, 3)[0] == 1
    assert benchmark.run_state(tmp_path, 3) == dict(
        reservations=1, remaining=2, lean_invocations=0, unknown_invocations=1,
        submissions=[dict(sequence=1, status="PENDING_OR_INTERRUPTED", compiler_invoked=None)])


def test_guard_does_not_count_as_compilation(tmp_path, monkeypatch):
    folder, manifest, manifest_hash = benchmark.load(benchmark.REGISTRY, "LONG-B")
    candidate = tmp_path / "candidate.lean"
    candidate.write_bytes(b"theorem root : True := by sorry\n")
    args = argparse.Namespace(action="run", candidate=candidate,
                              sha256=benchmark.digest(candidate.read_bytes()), assets=None,
                              config=None, input_profile="public_regression", run_dir=tmp_path / "run",
                              project=tmp_path, lean_bin=None, trusted_host=True)
    monkeypatch.setattr(benchmark, "probe", lambda *_: {})
    result = benchmark.evaluate(args, folder, manifest, manifest_hash)
    assert result["status"] == "GUARD_REJECTED" and result["compiler_invoked"] is False
    assert result["run_state"]["reservations"] == 1
    assert result["run_state"]["lean_invocations"] == 0
    assert result["run_state"]["remaining"] == 2


@pytest.mark.parametrize("interrupt", [False, True])
def test_preflight_and_interrupted_reservation(tmp_path, monkeypatch, interrupt):
    folder, manifest, manifest_hash = benchmark.load(benchmark.REGISTRY, "LONG-B")
    candidate = tmp_path / "candidate.lean"
    candidate.write_bytes(b"theorem root : True := True.intro\n")
    args = argparse.Namespace(action="run", candidate=candidate,
                              sha256=benchmark.digest(candidate.read_bytes()), assets=None,
                              config=None, input_profile="public_regression", run_dir=tmp_path / "run",
                              project=tmp_path, lean_bin=None, trusted_host=True)
    if interrupt:
        def interrupted(*_, **__):
            raise KeyboardInterrupt()

        monkeypatch.setattr(benchmark, "probe", lambda *_: {})
        monkeypatch.setattr(Verifier, "verify_module", interrupted)
    else:
        def missing(*_):
            raise FileNotFoundError("Lake or Mathlib unavailable")

        monkeypatch.setattr(benchmark, "probe", missing)
    result = benchmark.evaluate(args, folder, manifest, manifest_hash)
    ledger = args.run_dir / "LONG-B"
    if interrupt:
        assert result["status"] == "INTERRUPTED" and result["compiler_invoked"] is None
        assert result["run_state"]["unknown_invocations"] == 1
        assert benchmark.read_json(ledger / "1" / "result.json")["status"] == "INTERRUPTED"
    else:
        assert result["status"] == "ENV_BLOCKED" and result["compiler_invoked"] is False
        assert result["run_state"]["reservations"] == 0
        assert len(list(ledger.glob("preflight-*.json"))) == 1


@pytest.mark.parametrize("reference", [False, True])
def test_candidate_and_reference_compile_bytes(monkeypatch, reference):
    source = "theorem root : True := True.intro\n"
    contract = "theorem ProofMeshBenchmarkContract.cert : True := _root_.root\n"
    seen = []

    def compiler(command, *, output, on_invoke, **_):
        actual = Path(command[-1]).read_bytes()
        seen.append(actual)
        on_invoke(command)
        output.write(b"'root' does not depend on any axioms\n")
        output.write(b"'ProofMeshBenchmarkContract.cert' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=[],
                                    trusted_suffix=contract, reviewed_source=reference,
                                    certificates=("ProofMeshBenchmarkContract.cert",))
    assert result["status"] == "VERIFIED" and result["compiler_invoked"] is True
    assert result["compiled_source_sha256"] == benchmark.digest(seen[0])
    assert result["command"] and result["resources"]["max_heartbeats"] == 400000
    if reference:
        assert seen[0].startswith(source.encode())
        assert contract.encode() in seen[0]
        assert b"#print axioms _root_.ProofMeshBenchmarkContract.cert" in seen[0]
        assert b"#print axioms _root_.root" not in seen[0]
    else:
        assert b"end ProofMeshBenchmarkCandidate\n#check _root_.root" in seen[0]
        assert b"#print axioms _root_.ProofMeshBenchmarkContract.cert" in seen[0]
        assert seen[0] != source.encode()


@pytest.mark.parametrize(("offending", "status"), [
    ("#check _root_.root", "ROOT_MISSING"),
    ("theorem ProofMeshBenchmarkContract.cert", "CONTRACT_MISMATCH"),
])
def test_distinguish_contract_diagnostics(monkeypatch, offending, status):
    def compiler(command, *, output, **_):
        lines = Path(command[-1]).read_text(encoding="utf-8").splitlines()
        line = next(i for i, content in enumerate(lines, 1) if content.startswith(offending))
        output.write(f"Proof.lean:{line}:1: error: type mismatch\n".encode())
        return 1, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    output = verifier.verify_module("theorem root : True := True.intro", declarations=["root"],
                                    allowed_imports=[], trusted_suffix="theorem ProofMeshBenchmarkContract.cert")
    assert output["status"] == status
    for source in ("instance : Inhabited True := ⟨True.intro⟩", "end ProofMeshBenchmarkCandidate",
                   "namespace ProofMeshBenchmarkContract"):
        rejected = verifier.verify_module("theorem root : True := True.intro\n" + source,
                                           declarations=["root"], allowed_imports=[])
        assert rejected["status"] == "GUARD_REJECTED"


def test_comment_before_import_stays_outside_section(monkeypatch):
    source = "/- copyright header -/\n-- line comment\nimport Mathlib\ntheorem root : True := True.intro\n"
    seen = []

    def compiler(command, *, output, **_):
        seen.append(Path(command[-1]).read_text(encoding="utf-8"))
        output.write(b"'root' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(
        "proofmesh.verifier.check_lean_source",
        lambda *args, **kwargs: proofmesh_verifier.GuardResult(ok=True, errors=[], imports=["Mathlib"])
        if hasattr(proofmesh_verifier, "GuardResult") else type("G", (), {"ok": True, "errors": [], "imports": ["Mathlib"]})(),
    )
    monkeypatch.setattr("proofmesh.verifier.run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=["Mathlib"])
    assert result["status"] == "VERIFIED"
    assert seen[0].index("import Mathlib") < seen[0].index("section ProofMeshBenchmarkCandidate")

    for spaced in ("import  Mathlib\ntheorem root : True := True.intro\n",
                   "import\tMathlib\ntheorem root : True := True.intro\n",
                   "  import Mathlib\ntheorem root : True := True.intro\n",
                   "\timport Mathlib\ntheorem root : True := True.intro\n"):
        seen.clear()
        res = verifier.verify_module(spaced, declarations=["root"], allowed_imports=["Mathlib"])
        assert res["status"] == "VERIFIED"
        assert seen[0].index(spaced.splitlines()[0]) < seen[0].index("section ProofMeshBenchmarkCandidate")


def test_run_compiler_spawn_failure_skips_on_invoke(tmp_path):
    invoked = []
    with (tmp_path / "out.log").open("wb+") as output:
        with pytest.raises(FileNotFoundError):
            proofmesh_verifier.run_compiler(
                ["definitely-missing-proofmesh-exe"], output=output, cwd=tmp_path,
                timeout=5, local=False, on_invoke=invoked.append,
            )
    assert invoked == []


def test_crlf_and_timeout_axiom_parsing(monkeypatch):
    def crlf_compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        output.write(
            b"'root' does not depend on any axioms\r\n"
            b"'ProofMeshBenchmarkContract.cert' depends on axioms: [propext, Classical.choice, Quot.sound]\r\n"
        )
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", crlf_compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    crlf_res = verifier.verify_module(
        "theorem root : True := True.intro\n", declarations=["root"], allowed_imports=[],
        trusted_suffix="theorem ProofMeshBenchmarkContract.cert : True := _root_.root\n",
        certificates=("ProofMeshBenchmarkContract.cert",),
    )
    assert crlf_res["status"] == "VERIFIED"
    assert crlf_res["axioms"]["root"] == []
    assert crlf_res["axioms"]["ProofMeshBenchmarkContract.cert"] == ["Classical.choice", "Quot.sound", "propext"]
    assert "\r\n" in crlf_res["diagnostic"]

    def timeout_compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        output.write(b"'root' depends on axioms: [propext]\r\n")
        raise subprocess.TimeoutExpired(command, 5)

    monkeypatch.setattr("proofmesh.verifier.run_compiler", timeout_compiler)
    to_res = verifier.verify_module("theorem root : True := True.intro\n", declarations=["root"], allowed_imports=[])
    assert to_res["status"] == "TIMEOUT"
    assert to_res["exit_code"] is None
    assert to_res["compiler_invoked"] is True
    assert to_res["axioms"]["root"] == ["propext"]


def test_bounded_reads_guard_rejected_zero_attempts_and_omitted_axioms(tmp_path, monkeypatch):
    candidate = tmp_path / "huge.lean"
    candidate.write_bytes(b"a" * (benchmark.MAX_PROOF_BYTES + 10))
    orig_digest = benchmark.digest
    monkeypatch.setattr(
        benchmark, "digest",
        lambda data: (_ for _ in ()).throw(AssertionError("digest called on oversized"))
        if len(data) > benchmark.MAX_PROOF_BYTES else orig_digest(data),
    )
    assert benchmark.main(["run", "LONG-B", str(candidate), "--sha256", "a" * 64,
                           "--project", str(tmp_path), "--run-dir", str(tmp_path / "runs")]) == 1

    monkeypatch.undo()
    rejected = strict_history()
    rejected.update(status="GUARD_REJECTED", mathematical_target_passed=False, exit_code=None,
                    errors=1, verification_attempts=0, axioms={}, verified_parts=[])
    assert benchmark.validate_record(rejected, benchmark.REGISTRY, None)["status"] == "GUARD_REJECTED"
    with pytest.raises(ValueError, match="outside budget"):
        benchmark.validate_record(dict(rejected, status="COMPILE_FAILED", exit_code=1), benchmark.REGISTRY, None)

    small = b"theorem sample : True := True.intro\n"
    log = f"'{strict_history()['verified_parts'][0]}' depends on axioms: [propext]\n".encode()
    (tmp_path / "c.lean").write_bytes(small)
    (tmp_path / "s.log").write_bytes(log)
    omitted = dict(
        rejected, status="COMPILE_FAILED", exit_code=1, verification_attempts=1,
        **benchmark.source_counts(small), **benchmark.diagnostic_counts(log.decode()),
        candidate_sha256=benchmark.digest(small), log_sha256=benchmark.digest(log),
        evidence_files={"candidate": "c.lean", "log": "s.log"},
    )
    with pytest.raises(ValueError, match="axiom evidence"):
        benchmark.validate_record(omitted, benchmark.REGISTRY, tmp_path)


def test_truncated_compiler_output_fails_audit(monkeypatch):
    monkeypatch.setattr(proofmesh_verifier, "MAX_BENCHMARK_LOG_BYTES", 64)

    def noisy_compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        output.write(b"'root' does not depend on any axioms\n" + b"x" * 200)
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", noisy_compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    res = verifier.verify_module("theorem root : True := True.intro\n", declarations=["root"], allowed_imports=[])
    assert res["status"] == "AUDIT_FAILED"
    assert res["diagnostic_truncated"] is True


def test_env_blocked_preflight_record_roundtrips_compare(tmp_path, monkeypatch):
    candidate = tmp_path / "cand.lean"
    candidate.write_bytes(b"theorem root : True := True.intro\n")
    monkeypatch.setattr(benchmark, "probe", lambda *_: (_ for _ in ()).throw(ValueError("missing lean")))
    run_dir = tmp_path / "runs"
    assert benchmark.main([
        "run", "LONG-B", str(candidate), "--sha256", benchmark.digest(candidate.read_bytes()),
        "--project", str(tmp_path), "--run-dir", str(run_dir),
    ]) == 1
    result_path = next(run_dir.rglob("preflight-*.json"))
    rec = benchmark.read_json(result_path)
    assert rec["status"] == "ENV_BLOCKED" and rec["compiler_invoked"] is False and rec["verification_attempts"] == 0
    assert benchmark.main(["compare", str(result_path)]) == 0

