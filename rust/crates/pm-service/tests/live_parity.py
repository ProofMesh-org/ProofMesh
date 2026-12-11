"""Verify Rust live-service public/private projections against a canonical PG 16 schema."""
import json
import os
from contextlib import closing
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT))
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema

NOW = 1_800_000_000
EXTRA_INPUT_TOKENS = 2**70 + 17


def seed(db):
    with db.transaction() as conn:
        conn.execute(
            """INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,
            merged_source,merge_version,allowed_imports,priority,tags) VALUES
            ('parity','Conjectures.Demo.Parity','True','[]','mock','MERGED',
             'theorem Conjectures.Demo.Parity : True := by trivial',1,'[]',10,'[]'),
            ('extension','Conjectures.Demo.Extension','True','["Custom.Indexed"]','mock','ACTIVE',
             NULL,0,'["Custom.Indexed"]',10,'["private-tag"]'),
            ('unindexed','Conjectures.Demo.Unindexed','True','["Custom.Unindexed"]','mock','ACTIVE',
             NULL,0,'["Custom.Unindexed"]',30,'[]')"""
        )
        conn.execute(
            """INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_epoch,verified_body,
            contributor,model_id,model_family,harness) VALUES
            ('root','parity','True','[]','VERIFIED',2,'by trivial','bob:1','gpt-5.4','gpt','codex'),
            ('extension_root','extension','True','["Custom.Indexed"]','OPEN',0,NULL,NULL,'unknown',NULL,NULL),
            ('unindexed_root','unindexed','True','["Custom.Unindexed"]','OPEN',0,NULL,NULL,'unknown',NULL,NULL)"""
        )
        conn.execute(
            """INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,
            member_key,model_id,model_family,harness,started_at,last_activity_at,ended_at,
            active_seconds,verify_calls,compile_ms,saved_checkpoint,
            reported_input_tokens,reported_output_tokens,reported_total_tokens,outcome) VALUES
            ('parity','root',1,1,'ada:1','ada','gpt-5.4','gpt','codex',?,?,?,0,0,0,1,19,7,26,'CHECKPOINT'),
            ('parity','root',1,2,'bob:1','bob','gpt-5.4','gpt','codex',?,?,?,125,1,418,0,?,3,?,'VERIFIED')""",
            (NOW, NOW, NOW, NOW, NOW, NOW, 11 + EXTRA_INPUT_TOKENS, 14 + EXTRA_INPUT_TOKENS),
        )
        conn.execute(
            """INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at)
            VALUES ('parity','root','planner','planner','proof_idea','member','private task note',?)""",
            (NOW,),
        )
        conn.execute(
            """INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,tried_approach,
            lean_error_digest,verifiable_fact,recommended_action,model_family,compiler_fact,compiler_digest)
            VALUES ('unindexed_root',1,'MISSING_HYPOTHESIS','strategy','approach','digest','fact','retry','unknown','fact','digest')"""
        )
        conn.execute(
            """INSERT INTO verifier_workers(worker_id,member_id,trusted,backend,last_heartbeat_at,
            jobs_completed,jobs_failed_env,total_compile_ms,capabilities,worker_version,max_concurrency)
            VALUES ('parity-worker','worker-owner',1,'mock',?,2,1,1500,?,'0.1.0',2)""",
            (NOW, json.dumps(dict(kinds=["L1"], modules=["Private.Module"], cached_overlays=["private-overlay"]))),
        )
        conn.execute(
            """INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
            VALUES ('fixture-grant','worker-owner','parity-worker','heavy','fixture-baseline',?)""",
            (NOW + 60,),
        )
        conn.execute(
            """INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at,manual_cooldown_until,
            cooldown_note,selfcheck_interval,selfcheck_at,selfcheck_due_at,selfcheck_state,selfcheck_result)
            VALUES ('cooldown-worker','mock',?,?,'private cooldown note',60,?,?,?,?)""",
            (
                NOW,
                NOW + 20,
                NOW - 5,
                NOW + 55,
                json.dumps({"L1": {"ok": True, "due_at": NOW + 55}}),
                json.dumps({"L1": {"ok": True}}),
            ),
        )
        conn.execute(
            """INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,status,
            execution_class,first_claimed_at,started_at,completed_at,quorum_conflict,blocked_on) VALUES
            ('queued','L2','mock','',?,'QUEUED',NULL,NULL,NULL,NULL,0,'["build"]'),
            ('env','L1','mock','',100,'FAILED','ENV_FAULT',102,102,109,1,'[]'),
            ('done','L1','mock','',110,'DONE',NULL,111,111,114,0,'[]')""",
            (NOW - 10,),
        )
        conn.execute(
            """INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,
            retry,expired,execution_class) VALUES ('done',1,'parity-worker','worker-owner',1,0,0,'SUCCESS'),
            ('env',1,'parity-worker','worker-owner',2.125,1,1,'ENV_FAULT')"""
        )
        conn.execute(
            """INSERT INTO module_build_jobs(build_key,module,backend,attempts,created_at,updated_at,
            diagnostic,assigned_worker) VALUES ('build','Private.Module','mock',2,123,124,'private build log','parity-worker')"""
        )
        conn.execute(
            """INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('extension',1,4,8)
            ON CONFLICT(task_id) DO UPDATE SET enabled=1"""
        )
        for member, expiry in [("ada", NOW + 600), ("research-only", NOW + 600), ("expired", 1)]:
            conn.execute(
                """INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
                operations,minutes,token_budget,status,operator,epoch,expires_at,created_at)
                VALUES ('extension','extension_root',1,'probe','owner','owner','[]',10,200,'LEASED',?,1,?,?)""",
                (member, expiry, NOW),
            )
        conn.execute(
            """INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,tokens_used,created_at)
            SELECT work_id,operator,'research-only:1',1,'observation','example',13,? FROM explorations
            WHERE operator='research-only'""",
            (NOW,),
        )
        attributed = conn.execute(
            """SELECT EXISTS(SELECT FROM pg_attribute
            WHERE attrelid='exploration_events'::regclass AND attname='model_id' AND NOT attisdropped)"""
        ).fetchone()[0]
        if attributed:
            conn.execute(
                """UPDATE exploration_events SET model_id='research-model', harness='claude-code'
                WHERE operator='research-only' AND kind='observation'"""
            )
        return attributed


with temporary_schema(prefix="pm_parity") as (dsn, schema), closing(ProofMeshDB(dsn, schema=schema)) as db:
    attributed = seed(db)
    with TemporaryDirectory() as temp:
        output = Path(temp) / "snapshots.json"
        args = ["--ignored", "--exact", "project_fixture_snapshots"]
        if binary := os.environ.get("PM_PARITY_TEST_BINARY"):
            command = [binary, *args]
        else:
            command = [
                "cargo",
                "test",
                "--manifest-path",
                "rust/Cargo.toml",
                "--locked",
                "-p",
                "pm-service",
                "--test",
                "live_parity",
                "--",
                *args,
            ]
        subprocess.run(
            command,
            cwd=ROOT,
            check=True,
            env={
                **os.environ,
                "PM_PARITY_NOW": str(NOW),
                "PM_PARITY_SCHEMA": schema,
                "PM_PARITY_OUTPUT": str(output),
            },
        )
        actual = json.loads(output.read_text(encoding="utf-8"))

    private = actual["private"]
    public = actual["public"]
    assert private["online"]["role_counts"]["researcher"] == 2
    assert private["tokens"]["self_reported_total"] == 53 + EXTRA_INPUT_TOKENS
    assert private["tokens"]["self_reported_exploration"] == 13
    model = "research-model" if attributed else "unknown"
    assert any(
        row["model_id"] == model and row["research_self_reported_tokens"] == 13
        for row in private["leaderboards"]["models"]
    )
    assert private["outcomes"]["assisted_handoffs"] == 1
    assert private["recent_activity"]["recent_completions"][0]["member_key"] == "bob"
    assert private["recent_activity"]["recent_notes"][0]["content"] == "private task note"
    assert private["online"]["verifiers"]["queue_wait_ms"]["p95"] == 2000
    assert private["online"]["verifiers"]["worker_attempt_ms"]["p50"] == 3000
    assert private["online"]["verifiers"]["build_details"][0]["diagnostic"] == "private build log"
    assert private["online"]["verifiers"]["capacity"]["CERTIFICATE"]["free_slots"] == 2

    workers = private["leaderboards"]["verifiers"]
    assert workers[0]["cached_overlays"] == ["private-overlay"]
    assert workers[1]["health_status"] == "COOLDOWN"
    assert workers[1]["cooldown_note"] == "private cooldown note"
    assert workers[1]["last_selfcheck"]["checks"]["L1"]["ok"] is True

    unindexed = next(task["solvability"] for task in private["tasks_summary"] if task["task_id"] == "unindexed")
    assert unindexed["missing_signature_indexes"] == ["Custom.Unindexed"]
    assert unindexed["blockers"] == ["signature index unavailable: Custom.Unindexed"]
    assert unindexed["failure_history"]["by_class"] == {"MISSING_HYPOTHESIS": 1}

    # Public audience redactions and terminal task solvability contract.
    assert public["recent_activity"]["recent_notes"] == []
    assert "member_key" not in public["recent_activity"]["recent_completions"][0]
    for audience in ("public", "private"):
        terminal = next(task for task in actual[audience]["tasks_summary"] if task["task_id"] == "parity")
        assert terminal["status"] == "MERGED"
        assert terminal["solvability"]["ready"] is True
        assert terminal["solvability"]["tags"] == terminal["solvability_tags"] == ["solvable"]
