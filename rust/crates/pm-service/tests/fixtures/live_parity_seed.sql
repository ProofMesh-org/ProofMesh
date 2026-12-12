-- Synthetic cluster activity at Unix time 1800000000.
-- The observation uses columns shared by attributed and legacy schemas.
INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,status,
    merged_source,merge_version,allowed_imports,priority,tags) VALUES
    ('parity','Conjectures.Demo.Parity','True','[]','mock','MERGED',
     'theorem Conjectures.Demo.Parity : True := by trivial',1,'[]',10,'[]'),
    ('extension','Conjectures.Demo.Extension','True','["Custom.Indexed"]','mock','ACTIVE',
     NULL,0,'["Custom.Indexed"]',10,'["private-tag"]'),
    ('unindexed','Conjectures.Demo.Unindexed','True','["Custom.Unindexed"]','mock','ACTIVE',
     NULL,0,'["Custom.Unindexed"]',30,'[]');

INSERT INTO nodes(node_id,task_id,statement,imports,status,lease_epoch,verified_body,
    contributor,model_id,model_family,harness) VALUES
    ('root','parity','True','[]','VERIFIED',2,'by trivial','bob:1','gpt-5.4','gpt','codex'),
    ('extension_root','extension','True','["Custom.Indexed"]','OPEN',0,NULL,NULL,'unknown',NULL,NULL),
    ('unindexed_root','unindexed','True','["Custom.Unindexed"]','OPEN',0,NULL,NULL,'unknown',NULL,NULL);

INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,agent_id,
    member_key,model_id,model_family,harness,started_at,last_activity_at,ended_at,
    active_seconds,verify_calls,compile_ms,saved_checkpoint,
    reported_input_tokens,reported_output_tokens,reported_total_tokens,outcome) VALUES
    ('parity','root',1,1,'ada:1','ada','gpt-5.4','gpt','codex',1800000000,1800000000,1800000000,0,0,0,1,19,7,26,'CHECKPOINT'),
    ('parity','root',1,2,'bob:1','bob','gpt-5.4','gpt','codex',1800000000,1800000000,1800000000,125,1,418,0,1180591620717411303452,3,1180591620717411303455,'VERIFIED');

INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at)
    VALUES ('parity','root','planner','planner','proof_idea','member','private task note',1800000000);

INSERT INTO negative_cache(node_id,version,failure_class,strategy_fingerprint,tried_approach,
    lean_error_digest,verifiable_fact,recommended_action,model_family,compiler_fact,compiler_digest)
    VALUES ('unindexed_root',1,'MISSING_HYPOTHESIS','strategy','approach','digest','fact','retry','unknown','fact','digest');

INSERT INTO verifier_workers(worker_id,member_id,trusted,backend,last_heartbeat_at,
    jobs_completed,jobs_failed_env,total_compile_ms,capabilities,worker_version,max_concurrency)
    VALUES ('parity-worker','worker-owner',1,'mock',1800000000,2,1,1500,'{"kinds": ["L1"], "modules": ["Private.Module"], "cached_overlays": ["private-overlay"]}','0.1.0',2);

INSERT INTO verifier_admissions(token_hash, member_id, worker_id, tier, baseline_id, expires_at)
    VALUES ('fixture-grant','worker-owner','parity-worker','heavy','fixture-baseline',1800000060);

INSERT INTO verifier_workers(worker_id,backend,last_heartbeat_at,manual_cooldown_until,
    cooldown_note,selfcheck_interval,selfcheck_at,selfcheck_due_at,selfcheck_state,selfcheck_result)
    VALUES ('cooldown-worker','mock',1800000000,1800000020,'private cooldown note',60,1799999995,1800000055,'{"L1": {"ok": true, "due_at": 1800000055}}','{"L1": {"ok": true}}');

INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,status,
    execution_class,first_claimed_at,started_at,completed_at,quorum_conflict,blocked_on) VALUES
    ('queued','L2','mock','',1799999990,'QUEUED',NULL,NULL,NULL,NULL,0,'["build"]'),
    ('env','L1','mock','',100,'FAILED','ENV_FAULT',102,102,109,1,'[]'),
    ('done','L1','mock','',110,'DONE',NULL,111,111,114,0,'[]');

INSERT INTO verification_attempts(job_id,epoch,worker_id,member_id,wait_seconds,
    retry,expired,execution_class) VALUES ('done',1,'parity-worker','worker-owner',1,0,0,'SUCCESS'),
    ('env',1,'parity-worker','worker-owner',2.125,1,1,'ENV_FAULT');

INSERT INTO module_build_jobs(build_key,module,backend,attempts,created_at,updated_at,
    diagnostic,assigned_worker) VALUES ('build','Private.Module','mock',2,123,124,'private build log','parity-worker');

INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit) VALUES ('extension',1,4,8)
    ON CONFLICT(task_id) DO UPDATE SET enabled=1;

INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
    operations,minutes,token_budget,status,operator,epoch,expires_at,created_at)
    VALUES
    ('extension','extension_root',1,'probe','owner','owner','[]',10,200,'LEASED','ada',1,1800000600,1800000000),
    ('extension','extension_root',1,'probe','owner','owner','[]',10,200,'LEASED','research-only',1,1800000600,1800000000),
    ('extension','extension_root',1,'probe','owner','owner','[]',10,200,'LEASED','expired',1,1,1800000000);

INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,tokens_used,created_at)
    SELECT work_id,operator,'research-only:1',1,'observation','example',13,1800000000 FROM explorations
    WHERE operator='research-only';
