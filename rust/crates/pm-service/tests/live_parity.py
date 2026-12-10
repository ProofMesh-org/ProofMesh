"""Compare two live-service audiences against Python on the same PostgreSQL schema."""
import difflib
import json
import os
from contextlib import closing
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT))
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier

NOW = 1_800_000_000
EXTRA_INPUT_TOKENS = 2**70 + 17


def seed(svc, db):
    svc.create_task("Conjectures.Demo.Parity", "True", task_id="parity", root_node_id="root")
    svc.claim_node("root", "ada:1", model_id="gpt-5.4", harness="codex")
    svc.save_checkpoint("root", "ada:1", "by trivial", release=True, input_tokens=19, output_tokens=7)
    svc.claim_node("root", "bob:1", model_id="gpt-5.4", harness="codex")
    svc.submit_proof("root", "bob:1", "by trivial", input_tokens=11, output_tokens=3)
    svc.create_task("Conjectures.Demo.Extension", "True", imports=["Custom.Indexed"], task_id="extension",
                    root_node_id="extension_root", tags=["private-tag"])
    svc.import_signatures.modules["Custom.Indexed"] = []
    svc.create_task("Conjectures.Demo.Unindexed", "True", imports=["Custom.Unindexed"], task_id="unindexed",
                    root_node_id="unindexed_root", priority=30)
    svc.post_note("parity", "private task note", node_id="root")
    with db.transaction() as conn:
        conn.execute("""UPDATE contribution_sessions SET active_seconds=125, compile_ms=418,
            reported_input_tokens=reported_input_tokens+?, reported_total_tokens=reported_total_tokens+?
            WHERE member_key='bob'""", (EXTRA_INPUT_TOKENS, EXTRA_INPUT_TOKENS))
        conn.execute("""INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,tried_approach,
            lean_error_digest,verifiable_fact,recommended_action,model_family,compiler_fact,compiler_digest)
            VALUES ('unindexed_root',1,'MISSING_HYPOTHESIS','strategy','approach','digest','fact','retry','unknown','fact','digest')""")
        conn.execute("""INSERT INTO verifier_workers(worker_id,member_id,trusted,backend,last_heartbeat_at,
            jobs_completed,jobs_failed_env,total_compile_ms,capabilities,worker_version,max_concurrency)
            VALUES ('parity-worker','worker-owner',1,'mock',?,2,1,1500,?,'0.1.0',2)""",
            (NOW, json.dumps(dict(kinds=["L1"], modules=["Private.Module"], cached_overlays=["private-overlay"]))))
        conn.execute("""INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
            VALUES ('fixture-grant','worker-owner','parity-worker','heavy','fixture-baseline',?)""", (NOW + 60,))
        conn.execute("""INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at,manual_cooldown_until,
            cooldown_note,selfcheck_interval,selfcheck_at,selfcheck_due_at,selfcheck_state,selfcheck_result)
            VALUES ('cooldown-worker','mock',?,?,'private cooldown note',60,?,?,?,?)""",
            (NOW, NOW + 20, NOW - 5, NOW + 55,
             json.dumps({'L1': {'ok': True, 'due_at': NOW + 55}}), json.dumps({'L1': {'ok': True}})))
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,status,
            execution_class,first_claimed_at,started_at,completed_at,quorum_conflict,blocked_on) VALUES
            ('queued','L2','mock','',?,'QUEUED',NULL,NULL,NULL,NULL,0,'["build"]'),
            ('env','L1','mock','',100,'FAILED','ENV_FAULT',102,102,109,1,'[]'),
            ('done','L1','mock','',110,'DONE',NULL,111,111,114,0,'[]')""", (NOW - 10,))
        conn.execute("""INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,
            retry,expired,execution_class) VALUES ('done',1,'parity-worker','worker-owner',1,0,0,'SUCCESS'),
            ('env',1,'parity-worker','worker-owner',2.125,1,1,'ENV_FAULT')""")
        conn.execute("""INSERT INTO module_build_jobs(build_key,module,backend,attempts,created_at,updated_at,
            diagnostic,assigned_worker) VALUES ('build','Private.Module','mock',2,123,124,'private build log','parity-worker')""")
        conn.execute("""INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('extension',1,4,8)
            ON CONFLICT(task_id) DO UPDATE SET enabled=1""")
        for member, expiry in [('ada', NOW + 600), ('research-only', NOW + 600), ('expired', 1)]:
            conn.execute("""INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
                operations,minutes,token_budget,status,operator,epoch,expires_at,created_at)
                VALUES ('extension','extension_root',1,'probe','owner','owner','[]',10,200,'LEASED',?,1,?,?)""", (member, expiry, NOW))
        conn.execute("""INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,tokens_used,created_at)
            SELECT work_id,operator,'research-only:1',1,'observation','example',13,? FROM explorations
            WHERE operator='research-only'""", (NOW,))
        attributed = conn.execute("""SELECT EXISTS(SELECT FROM pg_attribute
            WHERE attrelid='exploration_events'::regclass AND attname='model_id' AND NOT attisdropped)""").fetchone()[0]
        if attributed:
            conn.execute("""UPDATE exploration_events SET model_id='research-model', harness='claude-code'
                WHERE operator='research-only' AND kind='observation'""")
        return attributed


def compare(expected, actual, audience):
    # The Rust adapter adds host fields and removes the public completion identity.
    expected.update(maintenance=False, schedule=dict(generation=0, mode='normal', task_id=None, deadline=None))
    if audience == 'public':
        for row in expected['recent_activity']['recent_completions']:
            del row['member_key']
    # Phase 1 treats completed tasks as solvable (#286).
    for task in expected['tasks_summary']:
        if task['status'] == 'MERGED':
            task['solvability'].update(ready=True, tags=['solvable'])
            task['solvability_tags'] = ['solvable']
    terminal = next(task for task in actual['tasks_summary'] if task['task_id'] == 'parity')
    assert terminal['status'] == 'MERGED' and terminal['solvability']['ready'] is True
    assert terminal['solvability']['tags'] == terminal['solvability_tags'] == ['solvable']
    if actual != expected:
        def lines(value):
            return json.dumps(value, sort_keys=True, indent=2, ensure_ascii=False).splitlines()
        diff = difflib.unified_diff(lines(expected), lines(actual), fromfile='Python', tofile='Rust', lineterm='')
        raise AssertionError(audience + '\n' + '\n'.join(diff))


with temporary_schema(prefix="pm_parity") as (dsn, schema), closing(ProofMeshDB(dsn, schema=schema)) as db:
    svc = ProofMeshService(db, Verifier("mock"))
    with patch('time.time', return_value=float(NOW)):
        attributed = seed(svc, db)
        expected = {audience: svc.get_cluster_live(public=audience == 'public', host_started_at=NOW - 30)
                    for audience in ('public', 'private')}
    private = expected['private']
    assert private['online']['role_counts']['researcher'] == 2
    assert private['tokens']['self_reported_total'] == 53 + EXTRA_INPUT_TOKENS
    assert private['tokens']['self_reported_exploration'] == 13
    model = 'research-model' if attributed else 'unknown'
    assert any(row['model_id'] == model and row['research_self_reported_tokens'] == 13
               for row in private['leaderboards']['models'])
    assert private['outcomes']['assisted_handoffs'] == 1
    assert private['recent_activity']['recent_completions'][0]['member_key'] == 'bob'
    assert private['recent_activity']['recent_notes'][0]['content'] == 'private task note'
    assert private['online']['verifiers']['queue_wait_ms']['p95'] == 2000
    assert private['online']['verifiers']['worker_attempt_ms']['p50'] == 3000
    assert private['online']['verifiers']['build_details'][0]['diagnostic'] == 'private build log'
    assert private['online']['verifiers']['capacity']['CERTIFICATE']['free_slots'] == 2
    workers = private['leaderboards']['verifiers']
    assert workers[0]['cached_overlays'] == ['private-overlay']
    assert workers[1]['health_status'] == 'COOLDOWN'
    assert workers[1]['cooldown_note'] == 'private cooldown note'
    assert workers[1]['last_selfcheck']['checks']['L1']['ok'] is True
    unindexed = next(task['solvability'] for task in private['tasks_summary'] if task['task_id'] == 'unindexed')
    assert unindexed['missing_signature_indexes'] == ['Custom.Unindexed']
    assert unindexed['blockers'] == ['signature index unavailable: Custom.Unindexed']
    assert unindexed['failure_history']['by_class'] == {'MISSING_HYPOTHESIS': 1}
    with TemporaryDirectory() as temp:
        output = Path(temp) / 'snapshots.json'
        args = ['--ignored', '--exact', 'project_fixture_snapshots']
        if binary := os.environ.get('PM_PARITY_TEST_BINARY'):
            command = [binary, *args]
        else:
            command = ['cargo', 'test', '--manifest-path', 'rust/Cargo.toml', '--locked', '-p', 'pm-service',
                       '--test', 'live_parity', '--', *args]
        subprocess.run(command, cwd=ROOT, check=True,
                       env={**os.environ, 'PM_PARITY_NOW': str(NOW), 'PM_PARITY_SCHEMA': schema,
                            'PM_PARITY_OUTPUT': str(output)})
        actual = json.loads(output.read_text())
    for audience in expected:
        compare(expected[audience], actual[audience], audience)
