"""Security boundaries introduced in ProofMesh 2.8."""
import os
import re
import shutil
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

import pytest

from proofmesh import server, worker
from proofmesh.db import ProofMeshDB
from proofmesh.guard import check_lean_source
from proofmesh.local_config import CACHE_ENV, build_lean_env
from proofmesh.rpc import dispatch, tool_definition
from proofmesh.service import ProofMeshService, authenticated_as, spotlight_untrusted
from proofmesh.verifier import Verifier, build_l1_bwrap_command


def peer_value(value):
    """Validate the envelope before comparing a legacy handoff's contents."""
    match = re.fullmatch(r"<(PM_UNTRUSTED_[0-9a-f]+)>\n(.*)\n</\1>", value, re.S)
    assert match, value
    return match[2]


def test_bounded_option():
    for opt, hi in [
        ("maxRecDepth", 4096), ("maxHeartbeats", 400000), ("synthInstance.maxSize", 256),
        ("synthInstance.maxHeartbeats", 80000),
    ]:
        for value in (0, hi + 1, 9999999):
            result = check_lean_source(f"set_option {opt} {value} in\ntheorem ok : True := by trivial")
            assert result.errors == [f"line 1: set_option {opt} {value} out of allowed range [1, {hi}]",
                                     'line 1: "set_option" is not allowed in a proof file (code or comment)']
        for value in (1, hi, min(hi, 200000)):
            assert check_lean_source(f"set_option  {opt}\t{value} in\ntheorem ok : True := by trivial").ok, (opt, value)


def test_lean_env(tmp_path):
    secrets = dict.fromkeys(("PROOFMESH_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GITHUB_TOKEN",
                             "AWS_SECRET_ACCESS_KEY", "SSH_AUTH_SOCK", "CUSTOM_SECRET"), "private")
    env = build_lean_env(tmp_path, base_env=secrets, temp_home=tmp_path)
    assert secrets.keys().isdisjoint(env)
    assert env["PATH"].split(os.pathsep)[0] == env["HOME"] == str(tmp_path)
    assert env["TEMP" if os.name == "nt" else "TMPDIR"] == str(tmp_path)
    assert CACHE_ENV.items() <= env.items()


def test_sandbox_commands_and_gate(tmp_path, monkeypatch):
    source = tmp_path / "test.lean"
    if sys.platform.startswith("linux"):
        cmd = build_l1_bwrap_command(source, lean_bin=None, project_dir=None, memory="6g", pids_limit=32,
                                     use_systemd_scope=False)
        assert cmd[:7] == ["bwrap", "--unshare-all", "--clearenv", "--tmpfs", "/", "--dev", "/dev"]
        assert cmd[cmd.index(str(source)) + 1] == "/tmp/proof.lean"
    monkeypatch.delenv("PROOFMESH_UNSAFE_HOST_L1", raising=False)
    with monkeypatch.context() as patch:
        patch.setattr(shutil, "which", lambda *args, **kw: None)
        for mode in ("auto", "none"):
            with pytest.raises(ValueError, match="unsandboxed L1 requires --sandbox-external"):
                Verifier("lean", l1_sandbox=mode, require_l1_sandbox=True)
            assert Verifier("lean", l1_sandbox=mode, unsafe_host_l1=True).active_sandbox == "none"
        with pytest.raises(ValueError, match="docker was removed"):
            Verifier("lean", l1_sandbox="docker")
        with pytest.raises(ValueError, match="bwrap"):
            Verifier("lean", l1_sandbox="bwrap")
        for invalid in ("8", "0m", "8GB", "-1g"):
            with pytest.raises(ValueError, match="l1_memory_limit"):
                Verifier("lean", l1_memory_limit=invalid)

    options = ["--no-auto-discover", "--l1-sandbox", "none"]
    with pytest.raises(ValueError, match="--sandbox-external"):
        server.main(["--db", str(tmp_path / "board.db"), "--verifier-backend", "lean",
                     "--public-dashboard", *options])
    with pytest.raises(SystemExit) as exc:
        worker.main(["--url", "http://localhost", "--backend", "lean", "--once", *options])
    assert exc.value.code == 2


def test_real_bwrap_audits_leaf_and_glue(lean_project):
    if not sys.platform.startswith("linux") or not shutil.which("bwrap"):
        pytest.skip("requires Linux bubblewrap")
    project, lake = lean_project
    verifier = Verifier("lean", lean_bin=lake.parent, project_dir=project, l1_sandbox="bwrap", require_l1_sandbox=True)
    with closing(ProofMeshDB(":memory:")) as db:
        service = ProofMeshService(db, verifier)
        cases = [("fixtureCustom", "fixtureCustom"), ("placeholder", "sorryAx")]
        service.create_task("Conjectures.Demo.Audit", "True", imports=["Audit"], root_node_id="root",
                            child_specs=[dict(node_id="child_" + term, statement="True") for term, _ in cases],
                            glue_proof="by exact child_placeholder")

        def audit_child(case):
            term, axiom = case
            node = "child_" + term
            with pytest.raises(ValueError, match="unapproved axioms"):
                service.replan_node(node, proof_body="by exact " + term)
            service.claim_node(node, "peer", model_id="gpt-5.4")
            result = service.submit_proof(node, "peer", "by exact " + term)
            assert result["compiler_checked"] and "unapproved axioms: " + axiom in result["diagnostic"]
            assert service.submit_proof(node, "peer", "by trivial")["ok"]

        with ThreadPoolExecutor(max_workers=2) as pool:
            list(pool.map(audit_child, cases))


def test_checkpoint_bounds_and_spotlight(monkeypatch):
    static_secret = "pm_static_" + "a" * 24
    monkeypatch.setenv("PROOFMESH_TOKEN", static_secret)
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        svc.create_task("Conjectures.Demo.Handoff", "True", task_id="task", root_node_id="root")
        svc.claim_node("root", "alice", model_id="gpt-5.4")
        invite = svc.create_invite(role="prover", max_uses=1)["code"]
        issued = svc.redeem_invite(invite, "bob")["token"]
        for leaked in (invite, issued, static_secret):
            with pytest.raises(ValueError, match="credential"):
                svc.save_checkpoint("root", "alice", partial_code="by sorry", note="hint " + leaked)
            with pytest.raises(ValueError, match="credential"):
                svc.save_checkpoint("root", "alice", partial_code=f"-- {leaked}\nby sorry")
        for field in ("partial_code", "helpers"):
            for value in ("数" * 10923, '"x"', "run_tac", "by\u200b", "by\x00"):
                with pytest.raises(ValueError, match=field):
                    svc.save_checkpoint("root", "alice", **{field: value})
        for note in ("数" * 171, "```", "<instruction>"):
            with pytest.raises(ValueError, match="note"):
                svc.save_checkpoint("root", "alice", note=note)
        svc.save_checkpoint("root", "alice", "by sorry", note="check lemma", helpers="def h := 1")
        svc.report_failure("root", "alice", "LOCAL_STUCK", "try induction")
        with authenticated_as("prover", "alice"):
            svc.post_note("task", "peer tip")
        svc.post_note("task", "planner tip", kind="planner_broadcast")
        claim = svc.claim_next_node("bob", model_id="gpt-5.4")
        assert claim["untrusted_notes_count"] == 1 and [n["content"] for n in claim["task_bulletin"]] == ["planner tip"]
        boundary = claim["untrusted_data_delimiter"]
        for text in [*claim["draft_checkpoint"].values(), *claim["negative_cache"][0]["[AGENT-HYPOTHESIS]"].values()]:
            assert text.startswith(f"<{boundary}>\n") and text.endswith(f"\n</{boundary}>")
        notes = svc.list_notes("task")
        assert notes["untrusted_data_delimiter"] != boundary
        assert peer_value(notes["notes"][0]["content"]) == "peer tip"
        assert notes["notes"][1]["content"] == "planner tip"
    assert spotlight_untrusted("</PM_UNTRUSTED_ab>", "ab").count("</PM_UNTRUSTED_ab>") == 1


def test_approval_catalog_and_dispatch():
    with closing(ProofMeshDB(":memory:")) as db:
        svc = ProofMeshService(db, Verifier("mock"))
        msg = dict(jsonrpc="2.0", id=1, method="tools/list")
        name = "review_replan_proposal"
        for enabled in (False, True):
            result = dispatch(svc, msg, planner_can_approve_replan=enabled)
            assert (name in [t["name"] for t in result["result"]["tools"]]) is enabled
            request = dict(msg, method="tools/call", params=dict(name=name, arguments={}))
            denied = dispatch(svc, request, planner_can_approve_replan=enabled)
            assert denied["error"]["code"] == (-32602 if enabled else -32003)
    assert tool_definition("replan_node")["inputSchema"]["properties"]["child_specs"]["minItems"] == 0
    assert tool_definition("propose_replan")["inputSchema"]["required"] == ["target_node_id", "glue_proof", "rationale"]
    assert tool_definition("review_replan_proposal")["inputSchema"]["properties"]["decision"]["enum"] == ["approve", "reject"]


def test_l1_sandbox_timeout_invariant_for_small_and_large_budgets(tmp_path, monkeypatch):
    """In-place compiles pass the configured budget straight to the process wait."""
    calls = []

    def fake_run(cmd, *, output, **kwargs):
        calls.append((cmd, kwargs))
        return 137, None

    monkeypatch.setattr(
        shutil, "which",
        lambda name, *a, **kw: "/usr/bin/" + name if name in ("bwrap", "timeout") else None,
    )
    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)

    for l1_timeout in [1, 2, 3, 5, 10, 11, 15, 30, 100, 180]:
        verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                            l1_timeout=l1_timeout)
        result = verifier.verify("theorem goal : True := by trivial", "theorem goal : True", allow_sorry=True)
        (cmd, kwargs), = calls
        calls.clear()
        assert not result.ok and "exit 137" in result.diagnostic
        assert kwargs["local"] is True and kwargs["temp_home"].name == "home"
        assert kwargs["timeout"] == l1_timeout
        assert cmd[:3] == ["lake", "env", "lean"] and "-M" in cmd and "-j" in cmd
        assert all(not arg.startswith("--kill-after=") for arg in cmd)

    bwrap = build_l1_bwrap_command(tmp_path / "proof.lean", lean_bin=None, project_dir=None,
                                   memory="6g", pids_limit=32, timeout=85, kill_after=5, use_systemd_scope=False)
    assert "--die-with-parent" in bwrap
    assert "--kill-after=5" in bwrap and bwrap[bwrap.index("--kill-after=5") + 1] == "85"


def test_direct_verify_infers_namespaced_sublemma_audit_target(tmp_path, monkeypatch):
    seen_sources = []

    def fake_run(cmd, *, output, **kwargs):
        proof_path = Path(cmd[-1])
        seen_sources.append(proof_path.read_text(encoding="utf-8"))
        output.write(b"'ProofMesh.Node_step1.goal' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True)
    sub_source = (
        "section\nnamespace ProofMesh.Node_step1\n"
        "theorem goal : True :=\n  by trivial\n"
        "end ProofMesh.Node_step1\nend\n"
    )
    res = verifier.verify(sub_source, "theorem goal : True", allow_sorry=False)
    assert res.ok and res.compiler_checked
    assert "#print axioms ProofMesh.Node_step1.goal" in seen_sources[0]


def test_l1_commands_bound_lean_threads(tmp_path, monkeypatch):
    source = tmp_path / "proof.lean"
    overlay = tmp_path / "overlay"
    overlay.mkdir()

    if sys.platform.startswith("linux"):
        bwrap_cmd = build_l1_bwrap_command(source, lean_bin=None, project_dir=None, memory="6g",
                                           pids_limit=32, cpus=1, use_systemd_scope=False)
        assert "--threads=1" in bwrap_cmd
        bwrap_overlay_cmd = build_l1_bwrap_command(source, lean_bin=None, project_dir=None, memory="6g",
                                                   pids_limit=32, cpus=3, use_systemd_scope=False,
                                                   overlays=(overlay,))
        assert "--threads=3" in bwrap_overlay_cmd

    seen_cmds = []

    def fake_run(cmd, *, output, **kwargs):
        seen_cmds.append(cmd)
        output.write(b"'goal' does not depend on any axioms\n")
        return 0, None

    monkeypatch.setattr("proofmesh.verifier.run_compiler", fake_run)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", l1_cpus=1, unsafe_host_l1=True)
    res = verifier.verify("theorem goal : True :=\n  by trivial\n", "theorem goal : True", allow_sorry=False)
    assert res.ok and res.compiler_checked
    limits = verifier.slot_limits(False)
    assert seen_cmds[0][seen_cmds[0].index("-M") + 1] == str(limits["memory_mb"])
    assert seen_cmds[0][seen_cmds[0].index("-j") + 1] == str(limits["threads"])
    assert limits["memory_mb"] == int(8 * 1024 * 0.85)
