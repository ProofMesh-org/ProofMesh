"""STATEMENT_FALSE reports from distinct members move a node to NEEDS_REPLAN without compiler evidence (#220)."""

import pytest

from suite_helpers import mock_service

from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier
from test_v20a_multi_planner_dispatch import task


def report(svc, member, kind="STATEMENT_FALSE", approach=None, model="gpt-5.4", **extra):
    claim = svc.claim_node("treeRoot", member, model_id=model)
    return svc.report_failure("treeRoot", member, kind, approach or f"{member} found a counterexample",
                              lease_epoch=claim["lease_epoch"], **extra)


def status(svc):
    return svc.db.conn.execute("SELECT status FROM nodes WHERE node_id='treeRoot'").fetchone()[0]


def test_two_members_of_one_family_trigger_replan_without_compiler_evidence(tmp_path):
    with mock_service(tmp_path / "board.db") as svc:
        svc.create_task(**task("tree"))
        assert report(svc, "peer1")["status"] == "OPEN"
        result = report(svc, "peer2")
        assert result["status"] == "NEEDS_REPLAN" and result["replan_triggered"]
        assert result["replan_reason"] == "2 members reported STATEMENT_FALSE on version 1"
        [note] = svc.list_notes("tree", kind="blocker")["notes"]
        assert note["content"] == result["replan_reason"] and note["authority"] == "authoritative"
        assert status(svc) == "NEEDS_REPLAN"
        assert not svc.list_open_nodes("tree")


def test_one_member_reporting_repeatedly_counts_once(tmp_path):
    with mock_service(tmp_path / "board.db") as svc:
        svc.create_task(**task("tree"))
        for i, model in enumerate(("gpt-5.4", "qwen4-max", "kimi-k3.1-pro", "claude-opus-5")):
            result = report(svc, "peer1", approach=f"idea {i}", model=model)
            assert result["status"] == "OPEN" and not result["replan_triggered"]


def test_other_failure_classes_keep_the_compiler_evidence_gate(tmp_path):
    with mock_service(tmp_path / "board.db") as svc:
        svc.create_task(**task("tree"))
        report(svc, "peer1", "STATEMENT_FALSE")
        result = report(svc, "peer2", "LOCAL_STUCK")
        assert result["status"] == "OPEN" and not result["replan_triggered"]


def test_threshold_is_configurable(tmp_path, monkeypatch):
    with mock_service(tmp_path / "board.db") as svc:
        svc.statement_false_replan_members = 3
        svc.create_task(**task("tree"))
        assert report(svc, "peer1")["status"] == "OPEN"
        assert report(svc, "peer2")["status"] == "OPEN"
        assert report(svc, "peer3")["replan_reason"] == "3 members reported STATEMENT_FALSE on version 1"

    monkeypatch.setenv("PROOFMESH_STATEMENT_FALSE_REPLAN_MEMBERS", "4")
    with mock_service(tmp_path / "env.db") as svc:
        assert svc.statement_false_replan_members == 4


@pytest.mark.parametrize("value", [1, 51, "2", 2.0])
def test_threshold_rejects_out_of_range_values(tmp_path, value):
    with mock_service(tmp_path / "board.db") as svc:
        with pytest.raises(ValueError, match="STATEMENT_FALSE replan members"):
            ProofMeshService(svc.db, Verifier("mock"), statement_false_replan_members=value)


def test_new_version_starts_a_fresh_count(tmp_path):
    with mock_service(tmp_path / "board.db") as svc:
        svc.create_task(**task("tree"))
        report(svc, "peer1")
        assert report(svc, "peer2")["status"] == "NEEDS_REPLAN"
        svc.replan_node("treeRoot")
        assert status(svc) == "OPEN"
        assert report(svc, "peer3")["status"] == "OPEN"


def test_count_counterexamples_stay_with_planner_review(tmp_path):
    evidence = dict(instance="n = 4", reproduction="enumerate n <= 4", lhs_lower_bound=3, rhs_upper_bound=2)
    with mock_service(tmp_path / "board.db") as svc:
        svc.create_task(**task("tree"))
        assert report(svc, "peer1", count_counterexample=evidence)["counterexample_disposition"] == "PENDING"
        result = report(svc, "peer2")
        assert result["status"] == "OPEN" and not result["replan_triggered"]
