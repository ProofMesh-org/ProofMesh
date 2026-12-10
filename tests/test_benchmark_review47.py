"""Targeted regressions for the review comments on PR #47."""

import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

from proofmesh import benchmark, verifier as verifier_module
from proofmesh.guard import check_lean_source, visible_source
from proofmesh.verifier import Verifier


def _reference_receipt():
    _, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    contract = manifest["contract"]
    sha = manifest["reference"]["sha256"]
    return manifest, dict(schema_version=1, origin="local_lean", benchmark_id="LONG-B",
                          status="STRICT_PASS", mathematical_target_passed=True, exit_code=0,
                          errors=0, verification_attempts=1, compiler_invoked=True,
                          sequence=2, budget={"attempts": 3}, candidate_sha256=sha,
                          compiled_source_sha256="c" * 64, log_sha256="b" * 64,
                          contract_sha256=contract["checks"]["sha256"],
                          axioms={name: ["propext"] for name in contract["reference_audits"] + contract["certificates"]},
                          verified_parts=contract["roots"])


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
def test_guard_receipt_counts_zero_invocations(origin):
    _, row = _reference_receipt()
    row.update(origin=origin, status="GUARD_REJECTED", mathematical_target_passed=False,
               exit_code=None, errors=1, verification_attempts=0, compiler_invoked=False,
               axioms={}, verified_parts=[])
    valid = benchmark.validate_record(row, benchmark.REGISTRY, None)
    assert valid["sequence"] == 2 and valid["verification_attempts"] == 0
    for changes in ({"verification_attempts": 1}, {"verification_attempts": True},
                    {"compiler_invoked": True}, {"compiler_invoked": None},
                    {"compiler_invoked": 0}):
        with pytest.raises(ValueError, match="GUARD_REJECTED requires"):
            benchmark.validate_record(dict(row, **changes), benchmark.REGISTRY, None)
    # Old historical receipts may omit the invocation flag, but not the count.
    del row["compiler_invoked"]
    benchmark.validate_record(row, benchmark.REGISTRY, None)
    del row["verification_attempts"]
    with pytest.raises(ValueError, match="zero compiler invocations"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)


def test_pinned_reference_receipt_requires_every_audit():
    manifest, row = _reference_receipt()
    contract = manifest["contract"]
    assert len(contract["reference_audits"]) == 12
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == "STRICT_PASS"
    for name in set(contract["reference_audits"]) - set(contract["roots"]):
        incomplete = dict(row, axioms={k: v for k, v in row["axioms"].items() if k != name})
        with pytest.raises(ValueError, match="missing reference declaration audits"):
            benchmark.validate_record(incomplete, benchmark.REGISTRY, None)
    for name in contract["certificates"]:
        incomplete = dict(row, axioms={k: v for k, v in row["axioms"].items() if k != name})
        with pytest.raises(ValueError, match="missing trusted contract certificate audits"):
            benchmark.validate_record(incomplete, benchmark.REGISTRY, None)
    with pytest.raises(ValueError, match="current contract fingerprint"):
        benchmark.validate_record(dict(row, contract_sha256="d" * 64), benchmark.REGISTRY, None)
    with pytest.raises(ValueError, match="compile the appended contract"):
        benchmark.validate_record(dict(row, compiled_source_sha256=row["candidate_sha256"]), benchmark.REGISTRY, None)
    # Ordinary candidates still need the trusted certificate audits instead.
    row.update(candidate_sha256="a" * 64, compiled_source_sha256="c" * 64,
               axioms={name: [] for name in contract["roots"] + contract["certificates"]})
    benchmark.validate_record(row, benchmark.REGISTRY, None)
    del row["axioms"][contract["certificates"][0]]
    with pytest.raises(ValueError, match="missing trusted contract certificate audits"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)


@pytest.mark.parametrize("prefix", ["", "import Mathlib\n", "import Mathlib /- trailing\n  -/\n"])
def test_multiline_comment_does_not_swallow_wrapper(monkeypatch, prefix):
    source = (prefix + "/- header\n /- nested -/\n-/ theorem root : True := True.intro\n"
              "theorem another : True := True.intro\n")
    seen = []

    def compile_stub(command, *, output, **_):
        seen.append(Path(command[-1]).read_text(encoding="utf-8"))
        output.write(b"'root' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", compile_stub)
    if "trailing" in prefix:
        # The pre-existing import guard rejects this layout; test just the
        # wrapper's boundary independently of that grammar.
        from proofmesh.guard import GuardResult
        monkeypatch.setattr(verifier_module, "check_lean_source", lambda *_, **__: GuardResult(True))
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=["Mathlib"])
    assert result["status"] == "VERIFIED"
    visible = visible_source(seen[0])
    assert visible is not None
    scope = "section ProofMeshBenchmarkCandidate"
    assert scope in visible and visible.index(scope) < visible.index("theorem root")
    if prefix:
        assert visible.index("import Mathlib") < visible.index(scope)
    assert "/- header\n /- nested -/\n-/ theorem root" in seen[0]


@pytest.mark.parametrize("parent_exits", [False, True])
def test_non_wait4_timeout_kills_child_and_finishes_diagnostics(tmp_path, parent_exits):
    ready = tmp_path / "child.pid"
    child = ("import os, sys, time; from pathlib import Path; "
             "print('child-ready', flush=True); "
             "p = Path(sys.argv[1]); tmp = p.with_suffix('.tmp'); tmp.write_text(str(os.getpid())); os.replace(tmp, p); time.sleep(60)")
    parent = ("import subprocess, sys, time; from pathlib import Path; "
              "subprocess.Popen([sys.executable, '-S', '-c', sys.argv[1], sys.argv[2]]); "
              "print('parent-ready', flush=True); "
              "exec('while not Path(sys.argv[2]).exists(): time.sleep(0.02)'); "
              "print('parent-exiting' if sys.argv[3] == '1' else 'parent-waiting', flush=True); "
              "time.sleep(0 if sys.argv[3] == '1' else 60)")

    def wait_until_ready(_):
        deadline = time.monotonic() + 15
        while not ready.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        assert ready.exists(), "child did not start"

    with (tmp_path / "output.log").open("wb+") as output:
        def run():
            return verifier_module.run_compiler([sys.executable, "-S", "-c", parent, child, str(ready),
                                                 str(int(parent_exits))],
                                                output=output, cwd=tmp_path, timeout=2, local=False,
                                                max_output_bytes=4096, on_invoke=wait_until_ready)
        if parent_exits:
            assert run()[0] == 0
        else:
            with pytest.raises(subprocess.TimeoutExpired):
                run()
        output.seek(0)
        log = output.read()
    assert b"parent-ready" in log and b"child-ready" in log
    assert (b"parent-exiting" if parent_exits else b"parent-waiting") in log
    _assert_child_stopped(int(ready.read_text()))


@pytest.mark.parametrize("local", [False, True])
def test_bounded_compiler_output_is_drained(local, tmp_path):
    truncated = []
    with (tmp_path / "out.log").open("wb+") as output:
        code, peak = verifier_module.run_compiler(
            [sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'x' * 200000)"],
            output=output, cwd=tmp_path, timeout=5, local=local, max_output_bytes=128,
            on_truncate=lambda: truncated.append(True))
        output.seek(0)
        assert output.read() == b"x" * 128
    assert code == 0 and truncated
    if local and hasattr(os, "wait4"):
        assert peak is not None


def test_historical_strict_pass_requires_true_if_invocation_is_explicit():
    _, row = _reference_receipt()
    row["origin"] = "historical_external"
    for flag in (False, None, 0, 1, "true"):
        with pytest.raises(ValueError, match="STRICT_PASS requires compiler_invoked=true"):
            benchmark.validate_record(dict(row, compiler_invoked=flag), benchmark.REGISTRY, None)
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == "STRICT_PASS"
    del row["compiler_invoked"]
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == "STRICT_PASS"


@pytest.mark.parametrize("use_env", [False, True])
def test_relative_toolchain_is_resolved_for_probe_and_verifier(tmp_path, monkeypatch, use_env):
    monkeypatch.chdir(tmp_path)
    project = tmp_path / "project"
    project.mkdir()
    bin_dir = tmp_path / "toolchain" / "bin"
    bin_dir.mkdir(parents=True)
    options = [] if use_env else ["--lean-bin", "./toolchain/bin"]
    if use_env:
        monkeypatch.setenv("PROOFMESH_LEAN_BIN", "./toolchain/bin")
    else:
        monkeypatch.delenv("PROOFMESH_LEAN_BIN", raising=False)
    probes, verifiers = [], []

    def probe(project_arg, bin_arg, expected):
        probes.append((project_arg, bin_arg))
        assert project_arg == project and Path(bin_arg) == bin_dir
        return {}

    class FakeVerifier:
        active_sandbox = "none"

        def __init__(self, **kwargs):
            verifiers.append(kwargs)
            assert kwargs["project_dir"] == project and Path(kwargs["lean_bin"]) == bin_dir

        def verify_module(self, *_, **__):
            return dict(status="GUARD_REJECTED", errors=[], diagnostic="", axioms={}, compiler_invoked=False)

    monkeypatch.setattr(benchmark, "probe", probe)
    monkeypatch.setattr(benchmark, "Verifier", FakeVerifier)
    assert benchmark.main(["environment", "LONG-B", "--project", "./project", *options]) == 0
    candidate = tmp_path / "candidate.lean"
    candidate.write_bytes(b"theorem root : True := True.intro\n")
    assert benchmark.main(["run", "LONG-B", str(candidate), "--sha256", benchmark.digest(candidate.read_bytes()),
                           "--project", "./project", "--run-dir", "./run", "--trusted-host", *options]) == 1
    assert len(probes) == 2 and len(verifiers) == 1
    receipt = benchmark.read_json(tmp_path / "run" / "LONG-B" / "1" / "result.json")
    assert receipt["status"] == "GUARD_REJECTED" and receipt["verification_attempts"] == 0


@pytest.mark.parametrize("started", [False, True])
def test_compiler_io_error_preserves_invocation(monkeypatch, started):
    def compiler(command, *, on_invoke, output, **_):
        if started:
            on_invoke(command)
            output.write(b"partial diagnostic\n")
        raise OSError("simulated output failure" if started else "simulated spawn failure")

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", declarations=["root"], allowed_imports=[])
    assert result["status"] == ("ERROR" if started else "ENV_BLOCKED")
    assert result["launcher_invoked"] is started
    assert result["compiler_invoked"] is (None if started else False)
    assert ("command" in result) is started
    assert result["exit_code"] is None
    assert not result["compiler_checked"]
    assert result["diagnostic"] == ("partial diagnostic\n" if started else "")


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("status, attempts, invoked", [
    ("NOT_RUN", 0, False),
    ("COMPILE_FAILED", 1, True),
    ("AUDIT_FAILED", 1, True),
    ("TIMEOUT", 1, True),
    ("RESOURCE_LIMIT", 1, True),
    ("ROOT_MISSING", 1, True),
    ("CONTRACT_MISMATCH", 1, True),
    ("SEMANTIC_REVIEW_REQUIRED", 1, True),
])
def test_receipt_status_invocation_consistency(origin, status, attempts, invoked):
    _, row = _reference_receipt()
    row.update(origin=origin, status=status, mathematical_target_passed=False,
               exit_code=(0 if status == "AUDIT_FAILED" else 1 if status in {
                   "COMPILE_FAILED", "ROOT_MISSING", "CONTRACT_MISMATCH", "SEMANTIC_REVIEW_REQUIRED"} else None),
               verification_attempts=attempts, compiler_invoked=invoked,
               axioms={}, verified_parts=[])
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == status
    for flag in (not invoked, None, 0, 1):
        with pytest.raises(ValueError, match="requires compiler_invoked"):
            benchmark.validate_record(dict(row, compiler_invoked=flag), benchmark.REGISTRY, None)
    for count in (1 - attempts, True, None):
        with pytest.raises(ValueError, match="compiler invocations"):
            benchmark.validate_record(dict(row, verification_attempts=count), benchmark.REGISTRY, None)
    del row["compiler_invoked"]
    benchmark.validate_record(row, benchmark.REGISTRY, None)


def test_io_error_retains_partial_axiom_reports(monkeypatch):
    def compiler(command, *, on_invoke, output, **_):
        on_invoke(command)
        output.write(b"'good' depends on axioms: [propext]\r\n"
                     b"'bad' depends on axioms: [sorryAx]\r\n"
                     b"'ambiguous' does not depend on any axioms\n"
                     b"'ambiguous' does not depend on any axioms\n")
        raise OSError("pipe read failed")

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", allowed_imports=[],
                                    declarations=["good", "bad", "ambiguous", "missing"])
    assert result["status"] == "ERROR" and result["compiler_invoked"] is True
    assert result["exit_code"] is None and not result["compiler_checked"]
    assert result["errors"][0] == "pipe read failed"
    assert result["axioms"] == {"good": ["propext"], "bad": ["sorryAx"]}
    assert result["axiom_report_issues"] == {"bad": "unapproved", "ambiguous": "ambiguous", "missing": "missing"}


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
def test_environment_blocked_zero_invocations(origin):
    _, row = _reference_receipt()
    row.update(origin=origin, status="ENV_BLOCKED", mathematical_target_passed=False,
               compiler_invoked=False, launcher_invoked=False, verification_attempts=0,
               exit_code=None, axioms={}, verified_parts=[])
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] == 0
    for count in (1, -1, None, True):
        with pytest.raises(ValueError, match="zero compiler invocations"):
            benchmark.validate_record(dict(row, verification_attempts=count), benchmark.REGISTRY, None)
    for flag in (True, None, 0, 1):
        with pytest.raises(ValueError, match="compiler_invoked=false"):
            benchmark.validate_record(dict(row, compiler_invoked=flag, launcher_invoked=True), benchmark.REGISTRY, None)
    with pytest.raises(ValueError, match="zero compiler invocations"):
        benchmark.validate_record(dict(row, compiler_invoked=True, launcher_invoked=True,
                                       verification_attempts=1), benchmark.REGISTRY, None)
    # Preserve compatibility with older records that omit the explicit flag.
    del row["compiler_invoked"]
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] == 0
    with pytest.raises(ValueError, match="zero compiler invocations"):
        benchmark.validate_record(dict(row, verification_attempts=1), benchmark.REGISTRY, None)


@pytest.mark.parametrize("code, log, expected, invoked", [
    (1, b"lake: package unavailable\n", "ERROR", None),
    (124, b"lake: downloading\n", "TIMEOUT", None),
    (137, b"", "RESOURCE_LIMIT", None),
    (-9, b"", "RESOURCE_LIMIT", None),
    (1, b"Proof.lean:2:1: error: invalid import\n", "COMPILE_FAILED", True),
    (0, b"'root' does not depend on any axioms\n", "VERIFIED", True),
    (0, b"lake finished\n", "ERROR", None),
])
def test_launcher_does_not_prove_lean_invocation(monkeypatch, code, log, expected, invoked):
    def compiler(command, *, on_invoke, output, **_):
        on_invoke(command)
        output.write(log)
        return code, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", declarations=["root"], allowed_imports=[])
    assert result["launcher_invoked"] is True and result["compiler_invoked"] is invoked
    assert result["status"] == expected
    assert bool(result.get("compiler_invocation_evidence")) is bool(invoked)


@pytest.mark.parametrize("status", ["ERROR", "TIMEOUT", "RESOURCE_LIMIT"])
def test_unknown_invocations_roundtrip(status):
    _, row = _reference_receipt()
    row.update(status=status, mathematical_target_passed=False, exit_code=1,
               launcher_invoked=True, compiler_invoked=None, verification_attempts=None,
               verified_parts=[], axioms={})
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] is None
    with pytest.raises(ValueError):
        benchmark.validate_record(dict(row, verification_attempts=1), benchmark.REGISTRY, None)


@pytest.mark.parametrize("missing_cert", [False, True])
def test_reference_runner_requires_current_contract(tmp_path, monkeypatch, missing_cert):
    folder, manifest, manifest_hash = benchmark.load(benchmark.REGISTRY, "LONG-B")
    source = b"theorem root : True := True.intro\n"
    assets = tmp_path / "assets"
    assets.mkdir()
    manifest["reference"]["sha256"] = benchmark.digest(source)
    (assets / manifest["reference"]["file"]).write_bytes(source)
    contract = manifest["contract"]
    expected = contract["reference_audits"] + contract["certificates"]

    class FakeVerifier:
        active_sandbox = "none"

        def __init__(self, **_):
            pass

        def verify_module(self, candidate, *, declarations, certificates, trusted_suffix, reviewed_source, **_):
            assert candidate.encode() == source and reviewed_source
            assert declarations == contract["reference_audits"] and certificates == contract["certificates"]
            assert trusted_suffix == (folder / contract["checks"]["file"]).read_text(encoding="utf-8")
            names = expected[:-1] if missing_cert else expected
            return dict(status="VERIFIED", errors=[], diagnostic="", exit_code=0, compiler_invoked=True,
                        launcher_invoked=True, axioms={name: [] for name in names}, compiled_source_sha256="c" * 64)

    monkeypatch.setattr(benchmark, "probe", lambda *_: {})
    monkeypatch.setattr(benchmark, "Verifier", FakeVerifier)
    import argparse
    args = argparse.Namespace(action="reference", assets=assets, config=None, input_profile="public_regression",
                              run_dir=tmp_path / "run", project=tmp_path, lean_bin=None, trusted_host=True)
    result = benchmark.evaluate(args, folder, manifest, manifest_hash)
    assert result["status"] == ("ERROR" if missing_cert else "STRICT_PASS")
    assert result["mathematical_success_certified"] is not missing_cert
    assert result["contract_sha256"] == contract["checks"]["sha256"]


@pytest.mark.parametrize("header", ["import  Mathlib", "  import Mathlib", "import\tMathlib",
                                    "\timport  Mathlib", "import Mathlib  "])
def test_spaced_import_passes_real_guard_and_wrapper(monkeypatch, header):
    source = header + "\ntheorem root : True := True.intro\n"
    guard = check_lean_source(source, allowed_imports={"Mathlib"})
    assert guard.ok and guard.imports == ["Mathlib"]
    compiled = []

    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        compiled.append(Path(command[-1]).read_text(encoding="utf-8"))
        output.write(b"'root' does not depend on any axioms\n")
        return 0, None

    # Stub only the compiler. The real guard and source wrapper must agree.
    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=["Mathlib"])
    assert result["status"] == "VERIFIED" and result["compiler_invoked"] is True
    assert len(compiled) == 1
    assert compiled[0].index(header.rstrip()) < compiled[0].index("section ProofMeshBenchmarkCandidate")


@pytest.mark.parametrize("source", [
    "  import  Secret.Module\ntheorem root : True := True.intro\n",
    "import  Mathlib Secret.Module\ntheorem root : True := True.intro\n",
    "import  Mathlib\ntheorem root : True := True.intro\n  import  Secret.Module\n",
])
def test_spaced_import_does_not_weaken_guard(source):
    assert not check_lean_source(source, allowed_imports={"Mathlib"}).ok


def test_environment_blocked_history_import_rejects_claimed_compilation(tmp_path):
    _, row = _reference_receipt()
    row.update(origin="historical_external", status="ENV_BLOCKED", mathematical_target_passed=False,
               compiler_invoked=False, launcher_invoked=False, verification_attempts=0,
               exit_code=None, axioms={}, verified_parts=[])
    path = tmp_path / "record.json"
    benchmark.write_json(path, row)
    accepted = tmp_path / "accepted.json"
    assert benchmark.main(["import-history", str(path), "--output", str(accepted)]) == 0
    assert benchmark.read_json(accepted)[0]["verification_attempts"] == 0
    row.update(compiler_invoked=True, launcher_invoked=True, verification_attempts=1)
    benchmark.write_json(path, row)
    rejected = tmp_path / "rejected.json"
    assert benchmark.main(["import-history", str(path), "--output", str(rejected)]) == 1
    assert not rejected.exists()


@pytest.mark.parametrize("origin", ["local_lean", "historical_external"])
@pytest.mark.parametrize("bad", [
    {"axiom_report_issues": {"root": "ambiguous"}},
    {"diagnostic_truncated": True},
    {"diagnostic_truncated": 0},
    {"axiom_report_issues": None},
    {"compiler_checked": False},
])
def test_compare_rejects_incomplete_strict_diagnostics(tmp_path, origin, bad):
    _, row = _reference_receipt()
    row.update(origin=origin)
    path = tmp_path / "receipt.json"
    benchmark.write_json(path, dict(row, **bad))
    assert benchmark.main(["compare", str(path)]) == 1
    benchmark.write_json(path, dict(row, axiom_report_issues={}, diagnostic_truncated=False))
    assert benchmark.main(["compare", str(path)]) == 0


def test_invalid_binding_serialization_does_not_poison_run_directory(tmp_path):
    # json.loads accepts an overflowing exponent, even though the publisher
    # deliberately rejects non-finite values.
    import json
    directory = tmp_path / "run"
    with pytest.raises(ValueError):
        benchmark.bind_run(directory, json.loads('{"cost": 1e400}'))
    assert not (directory / ".binding").exists()
    assert not (directory / "run.json").exists()
    first = benchmark.bind_run(directory, {"cost": 1})
    assert benchmark.bind_run(directory, {"cost": 1}) == first


def test_failed_binding_publication_can_be_retried(tmp_path, monkeypatch):
    directory = tmp_path / "run"
    original = benchmark.publish_bytes

    def failed_publish(*_):
        assert (directory / ".binding").is_dir()
        raise OSError("simulated publication failure")

    monkeypatch.setattr(benchmark, "publish_bytes", failed_publish)
    with pytest.raises(OSError, match="publication failure"):
        benchmark.bind_run(directory, {"cost": 1})
    assert not (directory / ".binding").exists()
    assert not (directory / "run.json").exists()
    monkeypatch.setattr(benchmark, "publish_bytes", original)
    first = benchmark.bind_run(directory, {"cost": 2})
    assert benchmark.bind_run(directory, {"cost": 2}) == first


@pytest.mark.parametrize(("code", "status"), [
    (-9, "RESOURCE_LIMIT"),  # SIGKILL is the portable OOM signal
    (137, "RESOURCE_LIMIT"),  # shell-style OOM/sandbox kill
    (-15, "ERROR"),  # SIGTERM is a supervisor budget event, not OOM
    (143, "ERROR"),
])
def test_process_termination_is_only_a_resource_failure_for_oom_signals(monkeypatch, code, status):
    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        output.write(b"'root' depends on axioms: [propext]\n")
        return code, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", declarations=["root"], allowed_imports=[])
    assert result["status"] == status
    assert result["exit_code"] == code and result["compiler_invoked"] is True
    assert not result["compiler_checked"]
    assert result["axioms"] == {"root": ["propext"]}
    if code < 0:
        assert result["termination_signal"] == -code
    else:
        assert "termination_signal" not in result


@pytest.mark.parametrize("case, expected", [
    ("dependency_only", "COMPILE_FAILED"),
    ("same_basename_dependency", "COMPILE_FAILED"),
    ("mixed_dependency", "COMPILE_FAILED"),
    ("unrelated_warning", "SEMANTIC_REVIEW_REQUIRED"),
    ("multiline_contract_error", "CONTRACT_MISMATCH"),
    ("root_error", "ROOT_MISSING"),
    ("candidate_error", "COMPILE_FAILED"),
    ("certificate_audit_error", "COMPILE_FAILED"),
])
def test_contract_classification_uses_only_generated_source_diagnostics(monkeypatch, case, expected):
    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        path = Path(command[-1])
        lines = path.read_text(encoding="utf-8").splitlines()
        contract = next(i for i, line in enumerate(lines, 1) if line.startswith("theorem cert"))
        root = next(i for i, line in enumerate(lines, 1) if line.startswith("#check _root_.root"))
        candidate = next(i for i, line in enumerate(lines, 1) if line.startswith("theorem root"))
        audit = next(i for i, line in enumerate(lines, 1) if line == "#print axioms _root_.cert")
        logs = {
            "dependency_only": f"/dependency/Other.lean:{contract}:1: error: type mismatch\n",
            "same_basename_dependency": f"/dependency/{path.name}:{contract}:1: error: type mismatch\n",
            "mixed_dependency": (f"/dependency/Other.lean:{contract}:1: error: type mismatch\n"
                                 f"{path}:{contract}:1: error: unknown identifier\n"),
            "unrelated_warning": (f"{path}:{contract}:1: error: unknown identifier\n"
                                  "/dependency/Other.lean:1:1: warning: type mismatch\n"),
            "multiline_contract_error": f"{path}:{contract}:1: error:\nApplication type mismatch\n",
            "root_error": f"{path}:{root}:1: error: unknown identifier\n",
            "candidate_error": (f"{path}:{candidate}:1: error: unsolved goals\n"
                                f"{path}:{contract}:1: error: type mismatch\n"),
            "certificate_audit_error": f"{path}:{audit}:1: error: unknown identifier\n",
        }
        # Model the real trusted start marker, even when an error occurs in
        # another file. The status below is about diagnostic location.
        output.write((f'"{verifier_module.LEAN_START_MARKER}" : String\n' + logs[case]).encode())
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", declarations=["root"],
                                    allowed_imports=[], trusted_suffix="theorem cert : True := by trivial\n",
                                    certificates=["cert"])
    assert result["status"] == expected


def test_import_word_in_comments_preserves_existing_goldbach_policy():
    # The shared Goldbach guard deliberately rejects the word 'import' even
    # in trailing comments (see tests/test_guard.py). Do not silently relax
    # that policy as part of a benchmark-only maintenance change.
    source = "import  Mathlib\ntheorem root : True := True.intro\n-- import Mathlib\n"
    guard = check_lean_source(source, allowed_imports={"Mathlib"})
    assert not guard.ok and guard.imports == ["Mathlib"]


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("status", ["STRICT_PASS", "COMPILE_FAILED", "AUDIT_FAILED", "TIMEOUT",
                                    "RESOURCE_LIMIT", "ROOT_MISSING", "CONTRACT_MISMATCH",
                                    "SEMANTIC_REVIEW_REQUIRED", "ERROR", "INTERRUPTED", "TERMINAL_BLOCKED"])
def test_launcher_false_cannot_claim_compilation(origin, status):
    _, row = _reference_receipt()
    row.update(origin=origin, status=status, launcher_invoked=False,
               mathematical_target_passed=status == "STRICT_PASS")
    del row["compiler_invoked"]
    if status != "STRICT_PASS":
        row.update(exit_code=1, axioms={}, verified_parts=[])
    with pytest.raises(ValueError, match="launcher not invoked requires zero compiler invocations"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)
    row["verification_attempts"] = 0
    if status in {"ERROR", "INTERRUPTED", "TERMINAL_BLOCKED"}:
        with pytest.raises(ValueError, match="cannot have a process exit code or signal"):
            benchmark.validate_record(row, benchmark.REGISTRY, None)
        row["exit_code"] = None
        assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] == 0
        with pytest.raises(ValueError, match="cannot have a process exit code or signal"):
            benchmark.validate_record(dict(row, termination_signal=9), benchmark.REGISTRY, None)
    else:
        with pytest.raises(ValueError):
            benchmark.validate_record(row, benchmark.REGISTRY, None)


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
def test_files_checked_requires_accurate_axiom_issues(tmp_path, origin):
    manifest, row = _reference_receipt()
    contract = manifest["contract"]
    candidate = b"theorem present : True := True.intro\n"
    ambiguous, bad, missing = contract["roots"]
    log = (f"'{ambiguous}' does not depend on any axioms\n"
           f"'{ambiguous}' depends on axioms: [propext]\n"
           f"'{bad}' depends on axioms: [sorryAx]\n"
           "'hiddenHelper' does not depend on any axioms\n"
           "'hiddenHelper' depends on axioms: [propext]\n"
           "Proof.lean:1:1: error: failed\n")
    expected = {ambiguous: "ambiguous", bad: "unapproved", missing: "missing", "hiddenHelper": "ambiguous"}
    if origin == "local_lean":
        expected.update({name: "missing" for name in contract["certificates"]})
    row.update(origin=origin, status="COMPILE_FAILED", mathematical_target_passed=False,
               exit_code=1, verified_parts=[], axioms={bad: ["sorryAx"]},
               **benchmark.source_counts(candidate), **benchmark.diagnostic_counts(log),
               candidate_sha256=benchmark.digest(candidate), log_sha256=benchmark.digest(log.encode()),
               evidence_files={"candidate": "candidate.lean", "log": "lean.log"})
    (tmp_path / "candidate.lean").write_bytes(candidate)
    (tmp_path / "lean.log").write_bytes(log.encode())
    checked = benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)
    assert checked["evidence_level"] == "files_checked"
    assert checked["axiom_report_issues"] == expected
    assert not checked["mathematical_success_certified"]
    assert benchmark.validate_record(dict(row, axiom_report_issues=expected), benchmark.REGISTRY,
                                     tmp_path)["axiom_report_issues"] == expected
    for issues in ({}, {**expected, bad: "missing"}, {k: v for k, v in expected.items() if k != "hiddenHelper"}):
        with pytest.raises(ValueError, match="axiom report issues|unapproved axioms"):
            benchmark.validate_record(dict(row, axiom_report_issues=issues), benchmark.REGISTRY, tmp_path)


@pytest.mark.parametrize("candidate_error", [False, True])
def test_missing_root_with_appended_audit_error(monkeypatch, candidate_error):
    captured = []

    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        path = Path(command[-1])
        lines = path.read_text(encoding="utf-8").splitlines()
        positions = {line: i for i, line in enumerate(lines, 1)}
        logs = [f"{path}:{positions['#check _root_.absent']}:1: error: Unknown identifier `absent`",
                f"{path}:{positions['#print axioms _root_.absent']}:1: error: Unknown constant `absent`",
                "'present' does not depend on any axioms", "'cert' does not depend on any axioms"]
        if candidate_error:
            logs.append(f"{path}:{positions['theorem present : True := True.intro']}:1: error: unsolved goals")
        captured.append("\n".join(logs) + "\n")
        output.write(captured[0].encode())
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem present : True := True.intro\n", declarations=["present", "absent"],
                                    allowed_imports=[], trusted_suffix="theorem cert : True := True.intro\n",
                                    certificates=["cert"])
    assert result["status"] == ("COMPILE_FAILED" if candidate_error else "ROOT_MISSING")
    assert result["diagnostic"] == captured[0]
    assert result["axioms"] == {"present": [], "cert": []}
    assert result["axiom_report_issues"] == {"absent": "missing"}
    assert set(result["audit_command_lines"]) == {"present", "absent", "cert"}
    assert f":{result['audit_command_lines']['absent']}:1: error: Unknown constant" in result["diagnostic"]


@pytest.mark.parametrize("origin", ["local_lean", "historical_external"])
@pytest.mark.parametrize("issue", ["missing", "ambiguous", "unapproved"])
def test_verified_parts_cannot_overlap_axiom_issues(origin, issue):
    _, row = _reference_receipt()
    first, second, *_ = row["verified_parts"]
    row.update(origin=origin, status="COMPILE_FAILED", mathematical_target_passed=False,
               exit_code=1, axiom_report_issues={first: issue})
    with pytest.raises(ValueError, match="verified parts conflict"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)
    row["verified_parts"] = [second]
    with pytest.raises(ValueError, match="axiom report issues conflict"):
        benchmark.validate_record(row, benchmark.REGISTRY, None)
    if issue == "unapproved":
        row["axioms"][first] = ["sorryAx"]
    else:
        del row["axioms"][first]
    accepted = benchmark.validate_record(row, benchmark.REGISTRY, None)
    assert accepted["verified_parts"] == [second]
    assert accepted["axiom_report_issues"] == {first: issue}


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
                except FileNotFoundError:
                    return
            time.sleep(0.02)
        pytest.fail("compiler child still running")


@pytest.mark.parametrize("case", ["contract", "root"])
def test_truncated_diagnostics_never_reclassify_compile_failure(monkeypatch, case):
    def compiler(command, *, output, on_invoke, on_truncate, **_):
        on_invoke(command)
        path = Path(command[-1])
        lines = path.read_text(encoding="utf-8").splitlines()
        prefix = "theorem cert" if case == "contract" else "#check _root_.root"
        line = next(i for i, text in enumerate(lines, 1) if text.startswith(prefix))
        output.write(f"{path}:{line}:1: error: type mismatch\n".encode())
        on_truncate()
        return 1, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module("theorem root : True := True.intro", declarations=["root"],
                                    allowed_imports=[], trusted_suffix="theorem cert : True := True.intro\n",
                                    certificates=["cert"])
    assert result["status"] == "COMPILE_FAILED"
    assert result["diagnostic_truncated"] is True
    assert "semantic_review" not in result


def test_exported_task_contains_exact_public_contract_signatures(tmp_path):
    folder, manifest, _ = benchmark.load(benchmark.REGISTRY, "LONG-B")
    dest = tmp_path / "export"
    assert benchmark.main(["export", "LONG-B", str(dest)]) == 0
    task = (dest / "task.md").read_text(encoding="utf-8")
    assert benchmark.digest((dest / "task.md").read_bytes()) == manifest["task"]["sha256"]
    assert "def p (m : ℕ) (R x : ℝ) : ℝ" in task
    contract = (folder / "contract.lean").read_text(encoding="utf-8")
    import re
    assert len(manifest["contract"]["certificates"]) == len(manifest["contract"]["roots"])
    for certificate, root in zip(manifest["contract"]["certificates"], manifest["contract"]["roots"], strict=True):
        name = certificate.rsplit(".", 1)[-1]
        signature = re.search(rf"(?ms)^theorem {name}\b.*?(?= :=\n  _root_\.ProofMeshBaseline\.)", contract)[0]
        signature = signature.replace(f"theorem {name}", f"theorem {root.rsplit('.', 1)[-1]}")
        signature = signature.replace("_root_.ProofMeshBaseline.p", "p")
        assert signature in task


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("status", ["GUARD_REJECTED", "NOT_RUN", "ENV_BLOCKED", "ERROR"])
def test_no_compiler_cannot_claim_axiom_evidence(origin, status):
    _, row = _reference_receipt()
    root = row["verified_parts"][0]
    row.update(origin=origin, status=status, mathematical_target_passed=False,
               launcher_invoked=False, compiler_invoked=False, verification_attempts=0,
               exit_code=None, axioms={}, verified_parts=[])
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] == 0
    for changes in ({"axioms": {root: []}}, {"axioms": {root: []}, "verified_parts": [root]},
                    {"axiom_report_issues": {root: "missing"}}):
        with pytest.raises(ValueError, match="zero compiler invocations cannot have"):
            benchmark.validate_record(dict(row, **changes), benchmark.REGISTRY, None)
    del row["axioms"], row["verified_parts"]
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == status


def test_zero_call_log_cannot_contain_hidden_ambiguous_axiom_reports(tmp_path):
    _, row = _reference_receipt()
    candidate = b"theorem root : True := True.intro\n"
    log = "'root' does not depend on any axioms\n'root' depends on axioms: [propext]\n"
    (tmp_path / "candidate.lean").write_bytes(candidate)
    (tmp_path / "lean.log").write_bytes(log.encode())
    row.update(origin="historical_external", status="ENV_BLOCKED", mathematical_target_passed=False,
               launcher_invoked=False, compiler_invoked=False, verification_attempts=0,
               exit_code=None, axioms={}, verified_parts=[],
               **benchmark.source_counts(candidate), **benchmark.diagnostic_counts(log),
               candidate_sha256=benchmark.digest(candidate), log_sha256=benchmark.digest(log.encode()),
               evidence_files={"candidate": "candidate.lean", "log": "lean.log"})
    with pytest.raises(ValueError, match="zero compiler invocations cannot have axiom reports"):
        benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)


@pytest.mark.parametrize("local", [False, True])
@pytest.mark.parametrize("code", [0, 1])
def test_exited_launcher_drains_and_cleans_inherited_stdout(tmp_path, local, code):
    ready = tmp_path / "child.pid"
    child = ("import os, sys, time; from pathlib import Path; "
             "print('child output', flush=True); "
             "p = Path(sys.argv[1]); tmp = p.with_suffix('.tmp'); tmp.write_text(str(os.getpid())); os.replace(tmp, p); time.sleep(60)")
    parent = ("import subprocess, sys, time; from pathlib import Path; "
              "subprocess.Popen([sys.executable, '-S', '-c', sys.argv[1], sys.argv[2]]); "
              "exec('while not Path(sys.argv[2]).exists(): time.sleep(0.02)'); "
              "print('parent done', flush=True); sys.exit(int(sys.argv[3]))")
    truncated = []
    with (tmp_path / "output.log").open("wb+") as output:
        actual, _ = verifier_module.run_compiler([sys.executable, "-S", "-c", parent, child,
                                                 str(ready), str(code)], output=output, cwd=tmp_path,
                                                timeout=10, local=local, max_output_bytes=4096,
                                                on_truncate=lambda: truncated.append(True))
        output.seek(0)
        assert b"parent done" in output.read()
        output.seek(0)
        assert b"child output" in output.read()
    assert actual == code and not truncated
    _assert_child_stopped(int(ready.read_text()))


def test_exited_launcher_bounded_drain_marks_incomplete_output(tmp_path, monkeypatch):
    # Simulate a pipe that never reports EOF (for example an escaped process).
    monkeypatch.setattr(verifier_module, "_available_pipe_reader", lambda _: lambda: None)
    truncated = []
    with (tmp_path / "output.log").open("wb+") as output:
        code, _ = verifier_module.run_compiler([sys.executable, "-S", "-c", "pass"], output=output,
                                               cwd=tmp_path, timeout=5, local=False, max_output_bytes=4096,
                                               on_truncate=lambda: truncated.append(True))
    assert code == 0 and truncated == [True]


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
def test_strict_pass_has_no_termination_signal(origin):
    _, row = _reference_receipt()
    row["origin"] = origin
    for signum in (9, 0, -9, True, "9"):
        with pytest.raises(ValueError, match="termination signal"):
            benchmark.validate_record(dict(row, termination_signal=signum), benchmark.REGISTRY, None)
    assert benchmark.validate_record(dict(row, termination_signal=None), benchmark.REGISTRY, None)["status"] == "STRICT_PASS"
    row.update(status="ERROR", mathematical_target_passed=False, exit_code=-9, termination_signal=9,
               verified_parts=[])
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["termination_signal"] == 9
    with pytest.raises(ValueError, match="termination signal"):
        benchmark.validate_record(dict(row, termination_signal=15), benchmark.REGISTRY, None)


@pytest.mark.parametrize("number", ["NaN", "Infinity", "-Infinity", "1e400", "-1e400"])
@pytest.mark.parametrize("action", ["compare", "import-history"])
def test_nonfinite_metadata_produces_structured_cli_error(tmp_path, capsys, number, action):
    import json
    _, row = _reference_receipt()
    row["origin"] = "historical_external"
    path = tmp_path / "receipt.json"
    path.write_text(json.dumps(row)[:-1] + ', "extra": {"value": ' + number + '}}', encoding="utf-8")
    output = tmp_path / "archive.json"
    args = [action, str(path)] + (["--output", str(output)] if action == "import-history" else [])
    assert benchmark.main(args) == 1
    captured = capsys.readouterr()
    assert json.loads(captured.out)["status"] == "INVALID"
    assert not captured.err and not output.exists()


def test_comparison_delta_overflow_is_structured(tmp_path, capsys):
    import json
    _, row = _reference_receipt()
    path = tmp_path / "receipt.json"
    benchmark.write_json(path, [dict(row, duration_ms=-1e308), dict(row, duration_ms=1e308)])
    assert benchmark.main(["compare", str(path), "--baseline-index", "0"]) == 1
    captured = capsys.readouterr()
    assert json.loads(captured.out)["status"] == "INVALID"
    assert not captured.err


@pytest.mark.parametrize("source_path, diagnostic, expected", [
    ("/tmp/proof.lean", "/tmp/proof.lean:1:1: error: unknown module prefix", True),
    ("/tmp/proof.lean", "proof.lean:1:1: error: unknown module prefix", True),
    ("/tmp/proof.lean", "/deps/proof.lean:1:1: error: unknown module prefix", None),
    ("/tmp/Proof.lean", "/tmp/Proof.lean:1:1: error: invalid import", True),
])
def test_lean_start_diagnostics_follow_actual_source_path(source_path, diagnostic, expected):
    observed = {"requested_command": ["lake", "env", "lean", source_path], "launcher_invoked": True}
    Verifier._observe_lean_invocation(diagnostic, observed)
    assert observed["compiler_invoked"] is expected


@pytest.mark.skipif(os.name == "nt" or not hasattr(os, "waitid"), reason="POSIX waitid ownership test")
@pytest.mark.parametrize("local", [True, False])
@pytest.mark.parametrize("mode", ["normal", "timeout"])
def test_posix_group_cleanup_precedes_reaping(tmp_path, monkeypatch, local, mode):
    killpg = os.killpg
    events = []

    def check(pid, sig):
        # waitid with WNOWAIT works only while the process is still our child.
        state = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        events.append((pid, state is not None))
        killpg(pid, sig)

    monkeypatch.setattr(os, "killpg", check)
    with (tmp_path / "log").open("wb+") as output:
        if mode == "normal":
            code, _ = verifier_module.run_compiler([sys.executable, "-S", "-c", "pass"], output=output,
                                                    cwd=tmp_path, timeout=5, local=local)
            assert code == 0
        else:
            with pytest.raises(subprocess.TimeoutExpired):
                verifier_module.run_compiler([sys.executable, "-S", "-c", "import time; time.sleep(60)"],
                                             output=output, cwd=tmp_path, timeout=0.1, local=local)
    assert len(events) == 1
    pid, exited = events[0]
    assert exited is (mode == "normal")
    with pytest.raises(ChildProcessError):
        os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("status", ["GUARD_REJECTED", "NOT_RUN", "ENV_BLOCKED"])
def test_precompiler_receipt_state_matrix(origin, status):
    _, row = _reference_receipt()
    row.update(origin=origin, status=status, mathematical_target_passed=False,
               verification_attempts=0, compiler_invoked=False, launcher_invoked=False,
               exit_code=None, axioms={}, verified_parts=[])
    for change in ({"launcher_invoked": True}, {"launcher_invoked": None}, {"exit_code": 0},
                   {"exit_code": 1}, {"compiler_checked": True},
                   {"compiler_invocation_evidence": "lean_marker"}):
        with pytest.raises(ValueError):
            benchmark.validate_record(dict(row, **change), benchmark.REGISTRY, None)
    for name in ("compiler_invoked", "launcher_invoked", "exit_code"):
        del row[name]
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["verification_attempts"] == 0


@pytest.mark.parametrize("origin", ["local_lean", "historical_external"])
@pytest.mark.parametrize("status, code", [("AUDIT_FAILED", 0), ("COMPILE_FAILED", 1),
                                           ("ROOT_MISSING", 1), ("CONTRACT_MISMATCH", 1),
                                           ("SEMANTIC_REVIEW_REQUIRED", 1)])
def test_compiler_failure_exit_state_matrix(origin, status, code):
    _, row = _reference_receipt()
    row.update(origin=origin, status=status, mathematical_target_passed=False,
               exit_code=code, axioms={}, verified_parts=[])
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["status"] == status
    for wrong in (None, 1 - code, -9, True, "1"):
        with pytest.raises(ValueError):
            benchmark.validate_record(dict(row, exit_code=wrong), benchmark.REGISTRY, None)
    if status in {"ROOT_MISSING", "CONTRACT_MISMATCH", "SEMANTIC_REVIEW_REQUIRED"}:
        with pytest.raises(ValueError, match="complete diagnostics"):
            benchmark.validate_record(dict(row, diagnostic_truncated=True), benchmark.REGISTRY, None)


@pytest.mark.parametrize("origin", ["local_lean", "historical_external"])
def test_unknown_invocation_does_not_claim_observed_compiler_evidence(origin):
    _, row = _reference_receipt()
    root = row["verified_parts"][0]
    row.update(origin=origin, status="ERROR", mathematical_target_passed=False,
               exit_code=1, launcher_invoked=True, compiler_invoked=None, verification_attempts=None,
               verified_parts=[], axioms={})
    assert benchmark.validate_record(dict(row, axiom_report_issues={root: "missing"}),
                                     benchmark.REGISTRY, None)["compiler_invoked"] is None
    for change in ({"axioms": {root: []}}, {"axiom_report_issues": {root: "ambiguous"}},
                   {"compiler_checked": True}, {"compiler_invocation_evidence": "lean_marker"}):
        with pytest.raises(ValueError, match="unknown invocation"):
            benchmark.validate_record(dict(row, **change), benchmark.REGISTRY, None)


def test_explicit_audit_issues_are_consistent_in_both_directions():
    _, row = _reference_receipt()
    root = row["verified_parts"][0]
    row.update(status="COMPILE_FAILED", mathematical_target_passed=False, exit_code=1,
               verified_parts=[], axioms={root: ["sorryAx"]})
    assert benchmark.validate_record(row, benchmark.REGISTRY, None)["axioms"] == row["axioms"]
    with pytest.raises(ValueError, match="unapproved axioms"):
        benchmark.validate_record(dict(row, axiom_report_issues={}), benchmark.REGISTRY, None)
    assert benchmark.validate_record(dict(row, axiom_report_issues={root: "unapproved"}),
                                     benchmark.REGISTRY, None)["axioms"] == row["axioms"]


def test_local_receipt_counts_one_invocation_not_cumulative_history():
    _, row = _reference_receipt()
    with pytest.raises(ValueError, match="at most once"):
        benchmark.validate_record(dict(row, verification_attempts=2), benchmark.REGISTRY, None)
    assert benchmark.validate_record(dict(row, origin="historical_external", verification_attempts=2),
                                     benchmark.REGISTRY, None)["verification_attempts"] == 2


def test_duplicate_json_keys_rejected_even_in_nested_metadata(tmp_path, capsys):
    import json
    _, row = _reference_receipt()
    path = tmp_path / "record.json"
    path.write_text(json.dumps(row)[:-1] + ', "extra": {"value": 0, "value": 1}}', encoding="utf-8")
    assert benchmark.main(["compare", str(path)]) == 1
    assert "duplicate JSON key" in json.loads(capsys.readouterr().out)["reason"]


@pytest.mark.parametrize("case, expected", [
    ("guard", "GUARD_REJECTED"), ("preflight", "ENV_BLOCKED"),
    ("spawn", "ENV_BLOCKED"), ("launcher_failure", "ERROR"),
    ("timeout_dependency", "TIMEOUT"), ("timeout_lean", "TIMEOUT"),
    ("signal", "RESOURCE_LIMIT"), ("io", "ERROR"), ("candidate", "COMPILE_FAILED"),
    ("root", "ROOT_MISSING"), ("contract", "CONTRACT_MISMATCH"),
    ("semantic", "SEMANTIC_REVIEW_REQUIRED"), ("truncated", "COMPILE_FAILED"),
    ("audit", "AUDIT_FAILED"), ("success", "STRICT_PASS"),
])
def test_evaluator_receipt_roundtrips_through_consistency_and_evidence(tmp_path, monkeypatch, case, expected):
    import argparse
    folder, manifest, manifest_hash = benchmark.load(benchmark.REGISTRY, "LONG-B")
    contract = manifest["contract"]
    candidate = tmp_path / "candidate.lean"
    candidate.write_text("theorem example_root : True := " + ("sorry" if case == "guard" else "True.intro") + "\n",
                         encoding="utf-8")
    roots, certificates = contract["roots"], contract["certificates"]

    def probe(*_):
        if case == "preflight":
            raise ValueError("missing toolchain")
        return {}

    def compiler(command, *, output, on_invoke, on_truncate, **_):
        if case == "spawn":
            raise FileNotFoundError("missing executable")
        on_invoke(command)
        path = Path(command[-1])
        lines = path.read_text(encoding="utf-8").splitlines()
        root = next(i for i, line in enumerate(lines, 1) if line == f"#check _root_.{roots[0]}")
        audit = next(i for i, line in enumerate(lines, 1) if line == f"#print axioms _root_.{roots[0]}")
        cert = next(i for i, line in enumerate(lines, 1) if line.startswith("theorem exact_polynomial "))
        candidate_line = next(i for i, line in enumerate(lines, 1) if line.startswith("theorem example_root "))
        marker = f'"{verifier_module.LEAN_START_MARKER}" : String\n'
        if case == "launcher_failure":
            output.write(b"lake: unavailable dependency\n")
            return 1, None
        if case == "timeout_dependency":
            output.write(b"/deps/Other.lean:1:1: error: dependency failed\n")
            raise subprocess.TimeoutExpired(command, 1)
        output.write(marker.encode())
        if case == "timeout_lean":
            raise subprocess.TimeoutExpired(command, 1)
        if case == "signal":
            return -9, None
        if case == "io":
            output.write(f"'{roots[0]}' does not depend on any axioms\n".encode())
            raise OSError("pipe failed")
        if case == "candidate":
            output.write(f"{path}:{candidate_line}:1: error: unsolved goals\n".encode())
            return 1, None
        if case == "root":
            output.write(f"{path}:{root}:1: error: unknown identifier\n{path}:{audit}:1: error: unknown constant\n".encode())
            return 1, None
        if case in {"contract", "semantic", "truncated"}:
            message = "unknown identifier" if case == "semantic" else "type mismatch"
            output.write(f"{path}:{cert}:1: error: {message}\n".encode())
            if case == "truncated":
                on_truncate()
            return 1, None
        for name in roots + certificates:
            if case == "audit" and name == certificates[-1]:
                output.write(f"'{name}' depends on axioms: [sorryAx]\n".encode())
            else:
                output.write(f"'{name}' does not depend on any axioms\n".encode())
        return 0, None

    monkeypatch.setattr(benchmark, "probe", probe)
    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    args = argparse.Namespace(action="run", candidate=candidate, sha256=benchmark.digest(candidate.read_bytes()),
                              assets=None, config=None, input_profile="public_regression", run_dir=tmp_path / "run",
                              project=tmp_path, lean_bin=None, trusted_host=True)
    result = benchmark.evaluate(args, folder, manifest, manifest_hash)
    assert result["status"] == expected
    assert benchmark.validate_record(result, benchmark.REGISTRY, None)["status"] == expected
    if case == "preflight":
        return
    receipt = args.run_dir / "LONG-B" / "1"
    persisted = benchmark.read_json(receipt / "result.json")
    assert benchmark.validate_record(persisted, benchmark.REGISTRY, None)["status"] == expected
    (receipt / "candidate.lean").write_bytes(candidate.read_bytes())
    persisted["evidence_files"] = {"candidate": "candidate.lean", "log": "lean.log"}
    checked = benchmark.validate_record(persisted, benchmark.REGISTRY, receipt)
    assert checked["evidence_level"] == "files_checked" and checked["status"] == expected
    assert not checked["mathematical_success_certified"]


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("status", ["GUARD_REJECTED", "NOT_RUN", "ENV_BLOCKED"])
@pytest.mark.parametrize("log", [
    '"ProofMeshBenchmarkLeanStarted" : String\n',
    "Candidate.lean:4:2: error: unknown identifier\n",
    "C:\\tmp\\Proof.lean:2:1: warning: unused variable\r\n",
])
def test_zero_call_evidence_rejects_lean_execution(tmp_path, origin, status, log):
    _, row = _reference_receipt()
    candidate = b"theorem root : True := True.intro\n"
    (tmp_path / "candidate.lean").write_bytes(candidate)
    row.update(origin=origin, status=status, mathematical_target_passed=False,
               launcher_invoked=False, compiler_invoked=False, verification_attempts=0,
               exit_code=None, axioms={}, verified_parts=[],
               **benchmark.source_counts(candidate), candidate_sha256=benchmark.digest(candidate),
               evidence_files={"candidate": "candidate.lean", "log": "lean.log"})
    path = tmp_path / "receipt.json"
    archive = tmp_path / "archive.json"

    def write_evidence(text):
        (tmp_path / "lean.log").write_bytes(text.encode())
        row.update(**benchmark.diagnostic_counts(text), log_sha256=benchmark.digest(text.encode()))
        benchmark.write_json(path, row)

    write_evidence(log)
    with pytest.raises(ValueError, match="zero compiler invocations conflict with Lean execution evidence"):
        benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)
    args = (["import-history", str(path), "--evidence-dir", str(tmp_path), "--output", str(archive)]
            if origin == "historical_external" else ["compare", str(path), "--evidence-dir", str(tmp_path)])
    assert benchmark.main(args) == 1 and not archive.exists()
    write_evidence("line 4: import Secret.Module is not allowed\n")
    assert benchmark.main(args) == 0
    assert benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)["evidence_level"] == "files_checked"
    if origin == "historical_external":
        assert benchmark.read_json(archive)[0]["evidence_level"] == "files_checked"


@pytest.mark.parametrize("origin", ["historical_external", "local_lean"])
@pytest.mark.parametrize("issue", ["none", "missing", "truncated", "placeholder", "unapproved"])
def test_audit_failed_must_match_reconstructed_audit(tmp_path, origin, issue):
    manifest, row = _reference_receipt()
    candidate = b"theorem root : True := True.intro\n"
    contract = manifest["contract"]
    names = contract["roots"] + (contract["certificates"] if origin == "local_lean" else [])
    last = names[-1]
    axioms = {name: [] for name in names}
    issues = {}
    if issue == "missing":
        del axioms[last]
        issues[last] = "missing"
    elif issue == "unapproved":
        axioms[last] = ["sorryAx"]
        issues[last] = "unapproved"
    log = '"ProofMeshBenchmarkLeanStarted" : String\n' + "".join(
        f"'{name}' depends on axioms: [{', '.join(uses)}]\n" if uses
        else f"'{name}' does not depend on any axioms\n" for name, uses in axioms.items())
    if issue == "placeholder":
        log += "Proof.lean:4:1: warning: declaration uses 'sorry'\n"
    (tmp_path / "candidate.lean").write_bytes(candidate)
    (tmp_path / "lean.log").write_bytes(log.encode())
    row.update(origin=origin, status="AUDIT_FAILED", mathematical_target_passed=False,
               launcher_invoked=True, compiler_invoked=True, verification_attempts=1,
               exit_code=0, axioms=axioms, axiom_report_issues=issues, verified_parts=[],
               diagnostic_truncated=issue == "truncated", **benchmark.source_counts(candidate),
               **benchmark.diagnostic_counts(log), candidate_sha256=benchmark.digest(candidate),
               log_sha256=benchmark.digest(log.encode()),
               evidence_files={"candidate": "candidate.lean", "log": "lean.log"})
    path = tmp_path / "receipt.json"
    archive = tmp_path / "archive.json"
    benchmark.write_json(path, row)
    args = (["import-history", str(path), "--evidence-dir", str(tmp_path), "--output", str(archive)]
            if origin == "historical_external" else ["compare", str(path), "--evidence-dir", str(tmp_path)])
    if issue == "none":
        with pytest.raises(ValueError, match="AUDIT_FAILED conflicts with the audit status"):
            benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)
        assert benchmark.main(args) == 1 and not archive.exists()
    else:
        assert benchmark.main(args) == 0
        assert benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)["status"] == "AUDIT_FAILED"
        if origin == "historical_external":
            assert benchmark.read_json(archive)[0]["status"] == "AUDIT_FAILED"


@pytest.mark.parametrize("header", [
    "-- copyright header\nimport Mathlib\n",
    "/- header\n /- nested -/\n-/\nimport Mathlib\n",
    "/- header -/ import Mathlib\n",
    "import Mathlib /- trailing\n -/\n",
    "import /- inline -/ Mathlib\n",
    "import Mathlib\n-- separator\nimport Mathlib.Data.Real.Basic\n",
])
def test_real_guard_and_wrapper_accept_commented_import_headers(monkeypatch, header):
    source = header + "theorem root : True := True.intro\n"
    allowed = ["Mathlib", "Mathlib.Data.Real.Basic"]
    guard = check_lean_source(source, allowed_imports=set(allowed))
    assert guard.ok and guard.imports
    seen = []

    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        seen.append(Path(command[-1]).read_text(encoding="utf-8"))
        output.write(b"'root' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=allowed)
    assert result["status"] == "VERIFIED" and result["compiler_invoked"] is True
    visible = visible_source(seen[0])
    scope = visible.index("section ProofMeshBenchmarkCandidate")
    assert visible.rindex("import ") < scope < visible.index("theorem root")
    assert visible.count("import ") == len(guard.imports)


@pytest.mark.parametrize("source", [
    "/- header -/\nimport Secret.Module\ntheorem root : True := True.intro\n",
    "-- header\nimport Mathlib\ntheorem root : True := True.intro\nimport Secret.Module\n",
    "/- sorry -/\nimport Mathlib\ntheorem root : True := True.intro\n",
    "/- unclosed header\nimport Mathlib\ntheorem root : True := True.intro\n",
])
def test_commented_header_does_not_relax_forbidden_token_or_import_policy(source):
    assert not check_lean_source(source, allowed_imports={"Mathlib"}).ok


@pytest.mark.parametrize("body, allowed", [
    ("section\nlocal instance : Inhabited Nat := ⟨0⟩\nend\n", True),
    ("local instance : Inhabited Nat := ⟨0⟩\n", True),
    ("section\nlocal /- scoped -/ instance : Inhabited Nat := ⟨0⟩\nend\n", True),
    ("section\ninstance : Inhabited Nat := ⟨0⟩\nend\n", False),
    ("instance : Inhabited Nat := ⟨0⟩\n", False),
    ("export Nat (zero)\n", False),
    ("namespace ProofMeshBenchmarkContract\nend ProofMeshBenchmarkContract\n", False),
    ("end\nsection\nlocal instance : Inhabited Nat := ⟨0⟩\n", False),
    ("section\nlocal instance : Inhabited Nat := ⟨0⟩\n", False),
])
def test_module_scoped_instances_preserve_contract_environment(monkeypatch, body, allowed):
    source = body + "theorem root : True := True.intro\n"
    calls = []

    def compiler(command, *, output, on_invoke, **_):
        on_invoke(command)
        calls.append(Path(command[-1]).read_text(encoding="utf-8"))
        output.write(b"'root' does not depend on any axioms\n'cert' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr(verifier_module, "run_compiler", compiler)
    verifier = Verifier(backend="lean", l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify_module(source, declarations=["root"], allowed_imports=[], certificates=["cert"],
                                    trusted_suffix="theorem cert : True := True.intro\n")
    if allowed:
        assert result["status"] == "VERIFIED" and len(calls) == 1
        assert (calls[0].index("local ") < calls[0].index("end ProofMeshBenchmarkCandidate")
                < calls[0].index("theorem cert"))
    else:
        assert result["status"] == "GUARD_REJECTED" and not calls
        assert result["compiler_invoked"] is False


@pytest.mark.parametrize('first, second', [(True, 1), (False, 0), (1, 1.0),
                                          ({'nested': [True]}, {'nested': [1]})])
def test_run_binding_distinguishes_json_types(tmp_path, first, second):
    path = tmp_path / 'run'
    binding = {'experiment': {'seed': first}, 'budget': {'attempts': 3}}
    identity = benchmark.bind_run(path, binding)
    assert benchmark.bind_run(path, {'budget': {'attempts': 3}, 'experiment': {'seed': first}}) == identity
    with pytest.raises(ValueError, match='run identity changed'):
        benchmark.bind_run(path, dict(binding, experiment={'seed': second}))
    assert benchmark.run_state(path, 3)['reservations'] == 0
    assert benchmark.bind_run(path, binding) == identity


@pytest.mark.parametrize('origin', ['local_lean', 'historical_external'])
@pytest.mark.parametrize('status, location, message', [
    ('ROOT_MISSING', 'root', 'unknown identifier'),
    ('CONTRACT_MISMATCH', 'contract', 'application type mismatch'),
    ('SEMANTIC_REVIEW_REQUIRED', 'contract', 'unknown identifier'),
])
def test_precise_failure_reconstructed_from_candidate_and_contract(tmp_path, origin, status, location, message):
    _, row = _reference_receipt()
    folder, manifest, _ = benchmark.load(benchmark.REGISTRY, 'LONG-B')
    contract = manifest['contract']
    candidate = b'theorem root : True := True.intro\n'
    suffix = (folder / contract['checks']['file']).read_text(encoding='utf-8')
    generated, layout = Verifier._candidate_layout(candidate.decode(), contract['roots'], suffix)
    generated, _ = Verifier._append_module_audits(generated, contract['roots'] + contract['certificates'])
    src = '/tmp/Proof.lean'
    root_start, contract_start, _ = layout
    line = root_start if location == 'root' else contract_start
    log = f'{src}:{line}:1: error: {message}\n'
    (tmp_path / 'candidate.lean').write_bytes(candidate)
    (tmp_path / 'lean.log').write_bytes(log.encode())
    row.update(origin=origin, status=status, mathematical_target_passed=False, exit_code=1,
               axioms={}, verified_parts=[], compiler_invoked=True, launcher_invoked=True,
               verification_attempts=1, compiled_source_sha256=benchmark.digest(generated.encode()),
               contract_sha256=contract['checks']['sha256'], requested_command=['lake', 'env', 'lean', src],
               **benchmark.source_counts(candidate), **benchmark.diagnostic_counts(log),
               candidate_sha256=benchmark.digest(candidate), log_sha256=benchmark.digest(log.encode()),
               evidence_files={'candidate': 'candidate.lean', 'log': 'lean.log'})
    assert benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)['status'] == status
    for field in ('requested_command', 'contract_sha256', 'compiled_source_sha256'):
        incomplete = dict(row)
        del incomplete[field]
        with pytest.raises(ValueError, match='precise failure classification'):
            benchmark.validate_record(incomplete, benchmark.REGISTRY, tmp_path)
    for other in {'ROOT_MISSING', 'CONTRACT_MISMATCH', 'SEMANTIC_REVIEW_REQUIRED'} - {status}:
        with pytest.raises(ValueError, match='reconstructed diagnostic locations'):
            benchmark.validate_record(dict(row, status=other), benchmark.REGISTRY, tmp_path)
    # Producer-provided line ranges do not determine attribution.
    candidate_line = next(i for i, line in enumerate(generated.splitlines(), 1) if line.startswith('theorem root'))
    log = f'{src}:{candidate_line}:1: error: type mismatch\n'
    (tmp_path / 'lean.log').write_bytes(log.encode())
    row.update(log_sha256=benchmark.digest(log.encode()), **benchmark.diagnostic_counts(log),
               audit_command_lines={'forged': candidate_line})
    with pytest.raises(ValueError, match='reconstructed diagnostic locations'):
        benchmark.validate_record(row, benchmark.REGISTRY, tmp_path)
    assert benchmark.validate_record(dict(row, status='COMPILE_FAILED'), benchmark.REGISTRY,
                                     tmp_path)['status'] == 'COMPILE_FAILED'


@pytest.mark.parametrize('origin', ['local_lean', 'historical_external'])
@pytest.mark.parametrize('status', ['COMPILE_FAILED', 'ROOT_MISSING', 'CONTRACT_MISMATCH', 'SEMANTIC_REVIEW_REQUIRED'])
def test_compile_failure_rejects_timeout_and_termination_exit_codes(origin, status):
    _, row = _reference_receipt()
    row.update(origin=origin, status=status, mathematical_target_passed=False, axioms={}, verified_parts=[])
    for code in (124, 137, 143):
        with pytest.raises(ValueError, match='timeout or termination exit code'):
            benchmark.validate_record(dict(row, exit_code=code), benchmark.REGISTRY, None)
    assert benchmark.validate_record(dict(row, exit_code=1), benchmark.REGISTRY, None)['status'] == status


@pytest.mark.parametrize('reference', [False, True])
def test_local_strict_pass_evidence_reconstructs_compiled_source(tmp_path, reference):
    folder, manifest, _ = benchmark.load(benchmark.REGISTRY, 'LONG-B')
    contract = manifest['contract']
    # Use a synthetic pinned reference, never the private mathematical proof.
    candidate = b'theorem root : True := True.intro\n'
    registry = tmp_path / 'registry'
    task = registry / 'LONG-B'
    task.mkdir(parents=True)
    for spec in (manifest['task'], contract['checks']):
        (task / spec['file']).write_bytes((folder / spec['file']).read_bytes())
    if reference:
        manifest['reference']['sha256'] = benchmark.digest(candidate)
    benchmark.write_json(task / 'benchmark.json', manifest)
    suffix = (task / contract['checks']['file']).read_bytes().decode()
    if reference:
        names = contract['reference_audits'] + contract['certificates']
        generated, _ = Verifier._append_module_audits(
            Verifier._reference_source(candidate.decode(), suffix), contract['certificates'])
    else:
        names = contract['roots'] + contract['certificates']
        generated, _ = Verifier._candidate_layout(candidate.decode(), contract['roots'], suffix)
        generated, _ = Verifier._append_module_audits(generated, names)
    log = ''.join(f"'{name}' does not depend on any axioms\n" for name in names)
    (tmp_path / 'candidate.lean').write_bytes(candidate)
    (tmp_path / 'lean.log').write_bytes(log.encode())
    _, row = _reference_receipt()
    row.update(candidate_sha256=benchmark.digest(candidate), log_sha256=benchmark.digest(log.encode()),
               compiled_source_sha256=benchmark.digest(generated.encode()),
               axioms={name: [] for name in names},
               **benchmark.source_counts(candidate), **benchmark.diagnostic_counts(log),
               evidence_files={'candidate': 'candidate.lean', 'log': 'lean.log'})
    checked = benchmark.validate_record(row, registry, tmp_path)
    assert checked['evidence_level'] == 'files_checked' and not checked['mathematical_success_certified']
    with pytest.raises(ValueError, match='compiled source fingerprint differs'):
        benchmark.validate_record(dict(row, compiled_source_sha256='f' * 64), registry, tmp_path)
