"""Compare the Rust projection to a Python Host reading the very same PG schema."""
import json
import os
from pathlib import Path
import subprocess
import sys
from contextlib import closing

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT))
from proofmesh.db import ProofMeshDB
from proofmesh.pg import temporary_schema
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier

with temporary_schema(prefix="pm_parity") as (dsn, schema), closing(ProofMeshDB(dsn, schema=schema)) as db:
    svc = ProofMeshService(db, Verifier("mock"))
    svc.create_task("Conjectures.Demo.Parity", "True", task_id="parity", root_node_id="root")
    svc.claim_node("root", "ada:1", model_id="gpt-5.4")
    svc.save_checkpoint("root", "ada:1", "by trivial", release=True, input_tokens=19, output_tokens=7)
    with db.transaction() as conn:
        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,status,execution_class)
            VALUES ('queued','L1','mock','',100,'QUEUED',NULL),('env','L1','mock','',101,'FAILED','ENV_FAULT')""")
        conn.execute("INSERT INTO verifier_workers(worker_id,trusted,backend,last_heartbeat_at,jobs_completed,jobs_failed_env,total_compile_ms) VALUES ('parity-worker',0,'mock',0,2,1,1500)")
    svc.create_task("Conjectures.Demo.Extension", "True", imports=["Custom.Indexed"], task_id="extension")
    svc.import_signatures.modules["Custom.Indexed"] = []
    import time
    with db.transaction() as conn:
        conn.execute("INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('parity',1,4,8) ON CONFLICT(task_id) DO UPDATE SET enabled=1")
        for member, expiry in [('ada',time.time()+600), ('research-only',time.time()+600), ('expired',1)]:
            conn.execute("""INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,operations,minutes,token_budget,status,operator,epoch,expires_at,created_at)
                VALUES ('parity','root',1,'probe','owner','owner','[]',10,200,'LEASED',?,1,?,?)""",(member,expiry,time.time()))
    expected = svc.get_cluster_live(public=True)
    assert expected['online']['role_counts']['researcher'] == 2
    assert expected['tokens']['self_reported_total'] == 26
    assert expected['online']['verifiers']['jobs']['FAILED_ENV'] == 1
    subprocess.run(['cargo','test','--manifest-path','rust/Cargo.toml','--locked','-p','pm-service','--test','live_parity','--','--ignored'], cwd=ROOT, env={**os.environ, 'PM_PARITY_EXPECTED':json.dumps(expected), 'PM_PARITY_SCHEMA':schema}, check=True)
