"""In-place execution: per-slot budgets, cgroup v2 sampling and OOM verdicts.

The Worker no longer spawns sibling containers, so these tests replace the old
Docker command/trailer assertions with the local compile contract (REF-7/REF-8)
and the two OOM verdicts (DEBT-14/DEBT-16).
"""

import json
import os
from contextlib import closing
from dataclasses import asdict
import sys
from pathlib import Path
from unittest.mock import Mock

import pytest

from proofmesh.db import ProofMeshDB
from proofmesh.verifier import (RESULT_TIMING_FIELDS, Verifier, VerifyResult, apply_execution_class,
                                cgroup_memory_evidence, cgroup_v2_cores, cgroup_v2_dir, cgroup_v2_memory,
                                memory_bytes, reported_out_of_memory, slot_memory_mb)
from proofmesh.verifier_pool import RemoteVerifier, validated_result
from proofmesh.worker import VerifierWorker


def test_slot_budget_is_a_hard_limit_with_headroom():
    assert memory_bytes("8g") == 8 * 1024 ** 3
    assert memory_bytes("512m") == 512 * 1024 ** 2
    assert slot_memory_mb("8g") == int(8 * 1024 * 0.85)
    assert slot_memory_mb("12g") == int(12 * 1024 * 0.85)
    for invalid in ("", "8", "0g", "8gb", "g8"):
        with pytest.raises(ValueError):
            memory_bytes(invalid)


def test_compile_command_carries_slot_memory_and_threads(monkeypatch, tmp_path):
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, 12.5

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", l1_memory_limit="8g",
                        unsafe_host_l1=True, l1_timeout=45)
    result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True")
    assert result.ok and result.compiler_checked and result.peak_rss_mb == 12.5
    command, options = calls[0]
    assert command[:3] == ["lake", "env", "lean"]
    assert command[command.index("-M") + 1] == str(slot_memory_mb("8g"))
    # Lean's own parallelism is shared across the compile slots instead of being
    # handed the full container core count to every slot (2 slots x 24 cores).
    per_slot = max(1, cgroup_v2_cores() // verifier.max_concurrency)
    assert command[command.index("-j") + 1] == str(per_slot)
    assert options["local"] is True and options["lean_path"] == ()
    assert result.container_startup_ms is None and isinstance(result.lean_compile_ms, int)
    assert result.resource_limits["slot_memory_mb"] == slot_memory_mb("8g")
    assert result.resource_limits["threads"] == per_slot


def test_per_slot_threads_never_drop_below_one(monkeypatch, tmp_path):
    """A 2-core container with 8 slots still gives every slot one Lean thread."""
    monkeypatch.setattr("proofmesh.verifier.cgroup_v2_cores", lambda: 2)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                        max_concurrency=8)
    assert verifier.slot_threads() == 1
    verifier.max_concurrency = 2
    assert verifier.slot_threads() == 1
    monkeypatch.setattr("proofmesh.verifier.cgroup_v2_cores", lambda: 24)
    assert verifier.slot_threads() == 12


def test_heavy_preflight_uses_the_l2_budget_in_the_same_process(monkeypatch, tmp_path):
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append((cmd, kwargs))
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, 8.0

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True, tier="heavy")
    assert verifier.tier == "heavy"
    assert verifier.preflight("theorem goal : True := by trivial", "theorem goal : True").ok
    command, options = calls[0]
    assert command[:3] == ["lake", "env", "lean"]
    assert command[command.index("-M") + 1] == str(slot_memory_mb("12g"))
    assert options["timeout"] > 900  # the preflight deadline trims a few milliseconds


def test_module_builds_do_not_gain_parallel_flags(monkeypatch, tmp_path):
    calls = []

    def fake_run(cmd, **kwargs):
        calls.append(cmd)
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    monkeypatch.setattr("proofmesh.verifier_inventory.local_inventory",
                        lambda *args, **kwargs: {"modules": ["Lib.Example"], "toolchain": None})
    monkeypatch.setattr("proofmesh.verifier.verify_toolchain_baseline", lambda *args, **kwargs: None)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    inventory = verifier.build_module("Lib.Example", "unused-image", {"lean_toolchain": "x"})
    assert inventory["modules"] == ["Lib.Example"]
    assert calls == [["lake", "build", "+Lib.Example:olean"]]


@pytest.mark.parametrize(("code", "diagnostic", "expected"), [
    (137, b"some compiler output\n", "exit 137"),
    (1, b"Proof.lean:1:0: error: out of memory\n", "out of memory"),
])
def test_oom_verdicts_from_exit_code_or_compiler_output(monkeypatch, tmp_path, code, diagnostic, expected):
    def fake_run(cmd, **kwargs):
        kwargs["output"].write(diagnostic)
        return code, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True")
    assert not result.ok and not result.compiler_checked and expected in result.diagnostic
    assert result.execution_class == "RESOURCE_LIMIT" and result.retryable
    assert not result.counts_toward_job_outcome


def test_module_results_report_resource_limit_for_oom():
    observed = {"compiler_invoked": False, "launcher_invoked": False}
    errors, checked, _ = Verifier._module_result("error: out of memory", 1, None, ("workspace",), observed)
    assert observed["status"] == "RESOURCE_LIMIT" and not checked
    assert any("out of memory" in error for error in errors)
    observed = {"compiler_invoked": False, "launcher_invoked": False}
    errors, checked, _ = Verifier._module_result("", 137, None, ("workspace",), observed)
    assert observed["status"] == "RESOURCE_LIMIT" and not checked and "137" in " ".join(errors)


def test_reported_out_of_memory_is_literal():
    assert reported_out_of_memory("error: out of memory")
    assert reported_out_of_memory("killed: Out Of Memory")
    assert reported_out_of_memory("compiler reported out of memory")
    assert not reported_out_of_memory("oom")
    assert not reported_out_of_memory("")


def test_cgroup_v2_memory_reads_peak_current_and_oom_events(tmp_path):
    group = tmp_path / "group"
    group.mkdir()
    (group / "memory.peak").write_text("314572800\n", encoding="utf-8")
    (group / "memory.current").write_text("104857600\n", encoding="utf-8")
    (group / "memory.events").write_text("low 0\nhigh 0\nmax 3\noom 1\noom_kill 2\n", encoding="utf-8")
    sample = cgroup_v2_memory(group)
    assert sample == {"peak": 314572800, "current": 104857600, "oom_kill": 2}
    evidence = cgroup_memory_evidence(dict(sample, oom_kill=1), sample)
    assert evidence["cgroup_oom_kill"] == 1 and evidence["memory_peak_mb"] == 300.0


def test_cgroup_v2_falls_back_to_v1_counters_and_unavailable_hosts(tmp_path):
    group = tmp_path / "group"
    group.mkdir()
    (group / "memory.max_usage_in_bytes").write_text("2097152\n", encoding="utf-8")
    (group / "memory.oom_control").write_text("oom_kill 0\n", encoding="utf-8")
    sample = cgroup_v2_memory(group)
    assert sample["peak"] == 2097152 and sample["oom_kill"] == 0 and sample["current"] is None
    assert cgroup_v2_memory(tmp_path / "absent") is None
    assert cgroup_memory_evidence(None, sample) is None


def test_cgroup_v2_membership_and_cpu_quota(tmp_path):
    proc = tmp_path / "proc"
    (proc / "self").mkdir(parents=True)
    root = tmp_path / "cgroup"
    (root / "container").mkdir(parents=True)
    (proc / "self/cgroup").write_text("0::/container\n", encoding="utf-8")
    (root / "container/cpu.max").write_text("200000 100000\n", encoding="utf-8")
    assert cgroup_v2_dir(proc, root) == root / "container"
    assert cgroup_v2_cores(proc, root) == min(os.cpu_count() or 1, 2)
    (proc / "self/cgroup").write_text("2:cpu:/legacy\n1:memory:/legacy\n", encoding="utf-8")
    assert cgroup_v2_dir(proc, root) is None


def test_compile_reads_cgroup_v2_peak_and_oom_kill(monkeypatch, tmp_path):
    samples = [dict(peak=1048576, current=524288, oom_kill=0),
               dict(peak=2097152, current=1048576, oom_kill=1)]

    def fake_run(cmd, **kwargs):
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    monkeypatch.setattr("proofmesh.verifier.cgroup_v2_memory", lambda *args, **kwargs: samples.pop(0))
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True")
    assert result.ok and result.resource_limits["compile_cgroup_oom_kill"] == 1
    assert result.resource_limits["memory_peak_mb"] == 2.0


def test_compile_falls_back_to_wait4_when_cgroup_v2_is_unavailable(monkeypatch, tmp_path):
    def fake_run(cmd, **kwargs):
        kwargs["output"].write(b"'goal' does not depend on any axioms\n")
        return 0, 64.0

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    monkeypatch.setattr("proofmesh.verifier.cgroup_v2_memory", lambda *args, **kwargs: None)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True")
    assert result.ok and result.peak_rss_mb == 64.0
    assert "compile_cgroup_oom_kill" not in result.resource_limits


def test_worker_and_host_timing_compatibility(tmp_path, monkeypatch):
    result = VerifyResult.failure("lean", "compile error")
    result.compiler_checked = True
    result.duration_ms = 600
    result.lean_compile_ms = 400
    result.container_startup_ms = 80
    result.peak_rss_mb = 12.5
    worker = Mock()
    worker._execute.return_value = result
    legacy = VerifierWorker._verification_result(worker, {"kind": "L1"})["result"]
    assert not set(legacy).intersection(RESULT_TIMING_FIELDS)
    assert validated_result(legacy) == VerifyResult(**legacy)
    assert all(getattr(VerifyResult(**legacy), key) is None for key in RESULT_TIMING_FIELDS)

    with closing(ProofMeshDB(tmp_path / "pool.db")) as db:
        pool = RemoteVerifier(db, "lean")
        with db.transaction() as conn:
            conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                            VALUES('timed','L1','lean','',10)""")
        monkeypatch.setattr("proofmesh.verifier_pool.time.time", lambda: 15)
        pool.record_heartbeat("worker", backend="lean", trusted=True, worker_version="2.12.0",
                              capabilities={"toolchain": "leanprover/lean4:v4.36.0", "modules": ["Std"]})
        job = pool.claim_job("worker", trusted=True, backend="lean")["job"]
        new = VerifierWorker._verification_result(worker, job)["result"]
        assert new == asdict(result)
        new["queue_wait_ms"] = 999
        monkeypatch.setattr("proofmesh.verifier_pool.time.time", lambda: 16)
        pool.complete_job("timed", "worker", job["lease_epoch"], new, trusted=True)
        with db.transaction(write=False) as conn:
            stored = json.loads(conn.execute("SELECT result_json FROM verification_jobs").fetchone()[0])
        assert stored == dict(apply_execution_class(result).receipt(), queue_wait_ms=5000)


@pytest.mark.parametrize("field", RESULT_TIMING_FIELDS)
def test_optional_timings_reject_invalid_worker_values(field):
    payload = asdict(Verifier("mock").verify("theorem goal : True := by trivial", "theorem goal : True"))
    assert payload["peak_rss_mb"] is None and all(payload[key] is None for key in RESULT_TIMING_FIELDS)
    for value in (True, -1, "5"):
        with pytest.raises(ValueError, match=field):
            validated_result(dict(payload, **{field: value}))


class _RecordingSlots:
    """Stand-in for ``Capacity`` that records that one compile slot was taken."""

    def __init__(self, inner):
        self.inner = inner
        self.entered = self.exited = 0

    def __enter__(self):
        self.entered += 1
        return self.inner.__enter__()

    def __exit__(self, *exc):
        self.exited += 1
        return self.inner.__exit__(*exc)

    def __getattr__(self, name):
        return getattr(self.inner, name)


@pytest.mark.parametrize("sandbox", [
    "none",
    pytest.param("bwrap", marks=pytest.mark.skipif(
        not sys.platform.startswith("linux"), reason="bwrap is Linux-only")),
])
def test_certificate_export_shares_the_l1_sandbox_and_slot_budget(monkeypatch, tmp_path, sandbox):
    """P2-2: certificate export used to run bare -- no sandbox, no slots, no -M/-j.

    The export now goes through ``Verifier.certificate_export``, so it gets the same
    bwrap root as L1/L2, the same compile lock and slot semaphore and the same Lean
    options; only the payload (the export shell script) differs.
    """
    from proofmesh import goldbach
    from proofmesh.verifier import _bwrap_rootfs

    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                        l2_timeout=90, max_concurrency=2)
    # Force the sandbox the Worker resolved rather than probing bwrap in the test host.
    verifier.active_sandbox = sandbox
    verifier.use_systemd_scope = False
    slots = _RecordingSlots(verifier._compile_slots)
    verifier._compile_slots = slots
    calls = []

    def fake_run(command, **kwargs):
        calls.append((command, kwargs))
        kwargs["output"].write(b"fixture export failure\n")
        return 1, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    module = "Conjectures.Demo.Export"
    source = f"import Main\n\ntheorem {module} : True := by trivial\n"
    with pytest.raises(ValueError, match="certificate export failed"):
        goldbach.certificate(verifier, source, module, "True", ["Main"])

    command, options = calls[0]
    assert options["local"] is True and options["timeout"] == 90
    per_slot = verifier.slot_threads()
    assert command[command.index("-M") + 1] == str(slot_memory_mb(verifier.l2_memory_limit))
    assert command[command.index("-j") + 1] == str(per_slot)
    assert slots.entered == 1 and slots.exited == 1
    if sandbox == "bwrap":
        # Same read-only root as an L1 compile, plus a writable export work tree.
        assert command[:len(_bwrap_rootfs())] == _bwrap_rootfs()
        assert f"--ro-bind {tmp_path.resolve()} {tmp_path.resolve()}" in " ".join(command)
        writable = [(command[index + 1], command[index + 2])
                    for index, part in enumerate(command) if part == "--bind"]
        # Cross-platform: the export tree name is asserted, not a POSIX temp prefix.
        assert writable and any(Path(source_dir).name.startswith("proofmesh-kproof-")
                                and source_dir == target for source_dir, target in writable)
        assert command[0] == "bwrap" and "lake" in command and "env" in command
    else:
        assert command[:4] == ["lake", "env", "sh", "-c"]
