//! SQL statements for `pm-data::repo::nodes::verification`.

pub(super) const LOCK_NODE_FOR_VERIFY: &str = "
SELECT task_id, status, version, lease_epoch, claimed_by, lease_expires_at,
       session_deadline_at, max_verify_attempts, verify_attempts_used
FROM nodes
WHERE node_id = $1
FOR UPDATE";

pub(super) const SELECT_NODE_BUDGET_SNAPSHOT: &str = "
SELECT status, claimed_by, lease_epoch, lease_expires_at,
       session_deadline_at, max_verify_attempts, verify_attempts_used
FROM nodes
WHERE node_id = $1";

pub(super) const SELECT_PUBLIC_VERIFICATION_JOB_BY_KEY: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND submission_id = $6
FOR UPDATE";

pub(super) const SELECT_IMPLICIT_RECOVERABLE_PUBLIC_JOBS: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE operation = $1
  AND member_id = $2
  AND agent_id = $3
  AND node_id = $4
  AND lease_epoch = $5
  AND request_digest = $6
  AND authenticated_member IS NOT DISTINCT FROM $7
  AND instance_session IS NOT DISTINCT FROM $8
  AND explicit_submission = 0
  AND status = 'FAILED'
  AND result_json IS NOT NULL
ORDER BY seq DESC
FOR UPDATE";

pub(super) const SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE job_id = $1";

pub(super) const SELECT_PUBLIC_VERIFICATION_JOB_BY_ID_FULL_FOR_UPDATE: &str = "
SELECT job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
       submission_id, authenticated_member, instance_session, explicit_submission,
       result_json, exception_type, request_digest
FROM public_verification_jobs
WHERE job_id = $1
FOR UPDATE";

pub(super) const SELECT_LATEST_WORKER_JOB: &str = "
SELECT status, execution_class, result_json
FROM verification_jobs
WHERE submission_operation = $1
  AND submission_member_id = $2
  AND submission_agent_id = $3
  AND node_id = $4
  AND submission_lease_epoch = $5
  AND submission_id = $6
  AND submission_request_digest = $7
ORDER BY seq DESC
LIMIT 1";

pub(super) const CAS_SYNC_PUBLIC_VERIFICATION_JOB: &str = "
UPDATE public_verification_jobs
SET result_json = $1
WHERE job_id = $2
  AND status = 'FAILED'
  AND result_json = $3
RETURNING job_id, operation, member_id, agent_id, status, node_id, node_version, lease_epoch,
          submission_id, authenticated_member, instance_session, explicit_submission,
          result_json, exception_type, request_digest";

pub(super) const REQUEUE_PUBLIC_VERIFICATION_JOB: &str = "
UPDATE public_verification_jobs
SET status = 'QUEUED',
    request_json = $1,
    result_json = NULL,
    exception_type = NULL,
    runner = NULL,
    runner_expires_at = NULL
WHERE job_id = $2
RETURNING job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
          authenticated_member, instance_session, explicit_submission, result_json,
          exception_type";

pub(super) const INSERT_PUBLIC_VERIFICATION_JOB: &str = "
INSERT INTO public_verification_jobs(
    job_id, operation, member_id, authenticated_member, instance_session, agent_id,
    node_id, node_version, lease_epoch, submission_id, request_digest, request_json,
    explicit_submission, status, result_json
) VALUES (
    'vj_' || replace(gen_random_uuid()::text, '-', ''),
    $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14
)
RETURNING job_id, operation, status, node_id, node_version, lease_epoch, submission_id,
          authenticated_member, instance_session, explicit_submission, result_json,
          exception_type";

pub(super) const TOUCH_NODE_FOR_VERIFY: &str = "
UPDATE nodes
SET initial_activity_deadline_at = NULL,
    lease_expires_at = $1,
    verify_attempts_used = verify_attempts_used + $2
WHERE node_id = $3 AND lease_epoch = $4 AND version = $5";

pub(super) const UPSERT_SUBMISSION_ATTEMPT_QUEUED: &str = "
INSERT INTO submission_attempts(
    operation, member_id, agent_id, node_id, lease_epoch, submission_id,
    request_digest, state, error, created_at, updated_at, draft_reserved
) VALUES ($1, $2, $3, $4, $5, $6, $7, 'QUEUED', '', $8, $8, $9)
ON CONFLICT (operation, member_id, agent_id, node_id, lease_epoch, submission_id) DO UPDATE SET
    request_digest = EXCLUDED.request_digest,
    state = 'QUEUED',
    error = '',
    draft_reserved = CASE
        WHEN submission_attempts.request_digest = EXCLUDED.request_digest
        THEN submission_attempts.draft_reserved
        ELSE 0
    END,
    created_at = CASE
        WHEN submission_attempts.request_digest = EXCLUDED.request_digest
        THEN submission_attempts.created_at
        ELSE EXCLUDED.created_at
    END,
    updated_at = EXCLUDED.updated_at
WHERE submission_attempts.state = 'FAILED'";

pub(super) const MARK_SUBMISSION_ATTEMPT_FAILED: &str = "
UPDATE submission_attempts
SET state = CASE WHEN state = 'DONE' THEN 'DONE' ELSE 'FAILED' END,
    error = CASE WHEN state = 'DONE' THEN error ELSE $1 END,
    updated_at = $2
WHERE operation = $3
  AND member_id = $4
  AND agent_id = $5
  AND node_id = $6
  AND lease_epoch = $7
  AND submission_id = $8
  AND request_digest = $9";

pub(super) const COMMIT_VERIFIED_LEAF_NODE: &str = "
UPDATE nodes
SET status = 'VERIFIED',
    imports = $1,
    verified_body = $2,
    verified_helpers = $3,
    glue_proof = NULL,
    glue_helpers = '',
    claimed_by = NULL,
    lease_expires_at = NULL,
    initial_activity_deadline_at = NULL,
    session_deadline_at = NULL,
    max_verify_attempts = NULL,
    token_budget = NULL,
    verify_attempts_used = 0,
    contributor = $4
WHERE node_id = $5 AND lease_epoch = $6 AND version = $7";

pub(super) const HAS_NON_TERMINAL_TASK_NODE: &str = "
SELECT EXISTS(
    SELECT 1 FROM nodes
    WHERE task_id = $1 AND status NOT IN ('DECOMPOSED', 'VERIFIED', 'PRUNED')
)";
