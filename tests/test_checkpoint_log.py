"""Unit tests for ProofMesh Python debug checkpoint logging (`pm.checkpoint.v1`)."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

from proofmesh.checkpoint_log import (
    CHECKPOINT_ENABLED_ENV,
    CHECKPOINT_PATH_ENV,
    CHECKPOINT_SCHEMA,
    CHECKPOINT_SLOW_MS_ENV,
    checkpoint_span,
    emit_checkpoint,
    redact_text,
)

ROOT = Path(__file__).resolve().parents[1]


def _load_inspector():
    spec = importlib.util.spec_from_file_location(
        "checkpoint_inspector_under_test",
        ROOT / "scripts" / "checkpoint_inspector.py",
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestCheckpointLog(unittest.TestCase):
    def test_checkpoint_disabled_is_noop(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "checkpoints.jsonl"
            env = {CHECKPOINT_PATH_ENV: str(out)}
            with mock.patch.dict(os.environ, env, clear=False):
                os.environ.pop(CHECKPOINT_ENABLED_ENV, None)
                rec = emit_checkpoint(
                    service="pm-worker",
                    layer="worker",
                    flow="verifier_queue",
                    stage="worker.heartbeat.send",
                )
            self.assertIsNone(rec)
            self.assertFalse(out.exists())

    def test_checkpoint_emits_redacted_jsonl_and_tags_slow(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "checkpoints.jsonl"
            env = {
                CHECKPOINT_ENABLED_ENV: "1",
                CHECKPOINT_PATH_ENV: str(out),
                CHECKPOINT_SLOW_MS_ENV: "50",
            }
            with mock.patch.dict(os.environ, env, clear=False):
                rec = emit_checkpoint(
                    service="pm-worker",
                    layer="worker",
                    flow="verifier_queue",
                    stage="worker.slot.complete",
                    outcome="error",
                    elapsed_ms=123.456,
                    job_id="vj_1234",
                    worker_id="w-1",
                    error_code="Authorization: Bearer tok_secret_999 dsn=postgresql://u:pw_hidden@db/pm",
                    anomaly_flags=["complete_409_conflict", "complete_409_conflict"],
                    detail={
                        "token": "raw-token",
                        "kproof": "binary-kproof",
                        "note": "session pm_web_abcdef987654 \u202e rtl",
                        "http_status": 409,
                    },
                )
            self.assertIsNotNone(rec)
            lines = out.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 1)
            parsed = json.loads(lines[0])
            self.assertEqual(parsed["schema"], CHECKPOINT_SCHEMA)
            self.assertEqual(parsed["elapsed_ms"], 123.46)
            self.assertTrue(parsed["slow"])
            self.assertEqual(parsed["anomaly_flags"], ["complete_409_conflict", "slow_stage"])
            self.assertEqual(parsed["detail"]["token"], "<REDACTED>")
            self.assertEqual(parsed["detail"]["kproof"], "<REDACTED>")
            self.assertNotIn("tok_secret_999", lines[0])
            self.assertNotIn("pw_hidden", lines[0])
            self.assertNotIn("abcdef987654", lines[0])
            self.assertNotIn("\u202e", lines[0])
            self.assertIn("postgresql://u:<REDACTED>@db/pm", parsed["error_code"])
            if os.name == "posix":
                self.assertEqual(out.stat().st_mode & 0o777, 0o600)

    def test_checkpoint_span_records_exception(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "span.jsonl"
            env = {
                CHECKPOINT_ENABLED_ENV: "true",
                CHECKPOINT_PATH_ENV: str(out),
                CHECKPOINT_SLOW_MS_ENV: "10000",
            }
            raised = False
            with mock.patch.dict(os.environ, env, clear=False):
                try:
                    with checkpoint_span(
                        service="goldbach-sync",
                        layer="sync",
                        flow="goldbach_sync",
                        stage="gb.sync.full.done",
                        task_id="L-1",
                    ) as ctx:
                        ctx["detail"]["phase"] = "fetch"
                        raise ValueError("boom pmx_secret_token")
                except ValueError:
                    raised = True

            self.assertTrue(raised)
            parsed = json.loads(out.read_text(encoding="utf-8").strip())
            self.assertEqual(parsed["outcome"], "error")
            self.assertEqual(parsed["error_code"], "ValueError")
            self.assertEqual(parsed["task_id"], "L-1")
            self.assertEqual(parsed["detail"]["phase"], "fetch")
            self.assertNotIn("pmx_secret_token", redact_text("pmx_secret_token"))

    def test_checkpoint_inspector_cross_service_analysis(self) -> None:
        inspector = _load_inspector()
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "combined.jsonl"
            env = {
                CHECKPOINT_ENABLED_ENV: "1",
                CHECKPOINT_PATH_ENV: str(out),
                CHECKPOINT_SLOW_MS_ENV: "50",
            }
            with mock.patch.dict(os.environ, env, clear=False):
                emit_checkpoint(
                    service="pm-host",
                    layer="data",
                    flow="prover_mcp",
                    stage="mcp.enqueue.done",
                    job_id="vj_orphan",
                    node_id="n_1",
                    lease_epoch=1,
                    after_state="QUEUED",
                    elapsed_ms=10.0,
                    anomaly_flags=["enqueue_no_worker_bridge"],
                    detail={"replayed": False},
                )
                emit_checkpoint(
                    service="goldbach-sync",
                    layer="sync",
                    flow="goldbach_sync",
                    stage="gb.task.transition",
                    task_id="L-osc",
                    before_state="ACTIVE",
                    after_state="GOLDBACH_STANDBY",
                    elapsed_ms=5.0,
                )
                emit_checkpoint(
                    service="goldbach-sync",
                    layer="sync",
                    flow="goldbach_sync",
                    stage="gb.task.transition",
                    task_id="L-osc",
                    before_state="GOLDBACH_STANDBY",
                    after_state="ACTIVE",
                    elapsed_ms=6.0,
                )
                emit_checkpoint(
                    service="goldbach-sync",
                    layer="sync",
                    flow="goldbach_sync",
                    stage="gb.task.transition",
                    task_id="L-osc",
                    before_state="ACTIVE",
                    after_state="GOLDBACH_STANDBY",
                    elapsed_ms=7.0,
                )

            report = inspector.inspect_checkpoint_files([out], trace_by="job_id")
            self.assertEqual(report["meta"]["events_valid"], 4)
            self.assertTrue(report["has_critical"])
            self.assertEqual(report["broken_hops"][0]["kind"], "enqueue_without_worker_claim")
            self.assertEqual(report["state_flaps"][0]["entity_id"], "L-osc")
            self.assertIn("CP-PRV-BRIDGE", {f["check_id"] for f in report["findings"]})
            rc = inspector.main(["--file", str(out), "--trace-by", "job_id"])
            self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
