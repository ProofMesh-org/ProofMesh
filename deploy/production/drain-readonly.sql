-- psql -XqAt -v ON_ERROR_STOP=1 -d service=proofmesh-production -f drain-readonly.sql
-- Require exit 0 AND one JSON row. Errors, timeouts and missing output block release.
-- A quiet sample cannot fence writers. Pause new dispatch separately and repeat
-- after draining the Host. Check the full migration ledger with the candidate.
\set ON_ERROR_STOP on
\set VERBOSITY terse
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL lock_timeout = '1s';
SET LOCAL statement_timeout = '8s';
SET LOCAL idle_in_transaction_session_timeout = '15s';
SET LOCAL row_security = off;
SET LOCAL max_parallel_workers_per_gather = 0;
-- Use only the first schema from the configured service. Never fall through
-- to same-named tables in another schema if the target is incomplete.
SELECT pg_catalog.current_schema() AS pm_schema \gset
SET LOCAL search_path = pg_catalog, pg_temp;

WITH
n AS (
    SELECT count(*) FILTER (WHERE status = 'LEASED' AND lease_expires_at > extract(epoch FROM now())) AS active,
           count(*) FILTER (WHERE status = 'LEASED' AND lease_expires_at <= extract(epoch FROM now())) AS expired,
           count(*) FILTER (WHERE status = 'LEASED' AND lease_expires_at IS NULL) AS no_expiry,
           count(*) FILTER (WHERE (status = 'LEASED') IS DISTINCT FROM (claimed_by IS NOT NULL)
                               OR (status <> 'LEASED' AND lease_expires_at IS NOT NULL)) AS inconsistent
    FROM :"pm_schema".nodes
),
w AS (
    SELECT count(*) FILTER (WHERE status = 'LEASED' AND expires_at > now()) AS active,
           count(*) FILTER (WHERE status = 'LEASED' AND expires_at <= now()) AS expired,
           count(*) FILTER (WHERE status = 'LEASED' AND expires_at IS NULL) AS no_expiry,
           count(*) FILTER (WHERE (status = 'LEASED') IS DISTINCT FROM (holder_id IS NOT NULL)
                               OR (status <> 'LEASED' AND expires_at IS NOT NULL)) AS inconsistent
    FROM :"pm_schema".pm_work_items
),
jobs AS (
    SELECT count(*) FILTER (WHERE pending IS NOT FALSE OR status IS DISTINCT FROM 'DONE') AS incomplete,
           count(*) FILTER (WHERE pending IS DISTINCT FROM (status = 'QUEUED')
                               OR (status = 'DONE' AND result_json IS NULL)) AS inconsistent
    FROM :"pm_schema".external_verification_jobs
),
v AS (
    SELECT count(*) FILTER (WHERE dispatch_state = 'dispatched') AS dispatched,
           count(*) FILTER (WHERE dispatch_state = 'pending_dispatch') AS pending,
           count(*) FILTER (WHERE dispatch_state = 'pending_dispatch'
                              AND (verifier_request_id <> '' OR verifier_request_json IS NOT NULL)) AS pending_bound,
           count(*) FILTER (WHERE dispatch_state IS NULL OR dispatch_state NOT IN
                              ('pending_dispatch', 'dispatched', 'completed', 'exhausted', 'skipped')) AS unknown_state
    FROM :"pm_schema".pm_delivery_verifications
),
objects AS (
    SELECT (SELECT count(*) FROM :"pm_schema".task_merge_retries) AS retries,
           (SELECT count(*) FROM :"pm_schema".pm_project_dispatch_guards WHERE active IS NOT FALSE) AS guards,
           (SELECT count(*) FROM :"pm_schema".contribution_sessions
            WHERE outcome = 'ACTIVE' OR ended_at IS NULL) AS open_contributions,
           -- Persistent settings are informative even when the Host has paused dispatch.
           (SELECT count(*) FROM :"pm_schema".tasks WHERE status = 'ACTIVE' AND dispatch_enabled = 1) AS accepting_tasks,
           (SELECT count(*) FROM :"pm_schema".pm_project_benches WHERE enabled) AS enabled_benches,
           count(*) AS ledger_count, max(version) AS ledger_version,
           count(*) FILTER (WHERE version = 0) AS baseline_count
    FROM :"pm_schema".schema_migrations
),
sessions AS (
    -- Restricted pg_stat_activity rows can hide backend_type and state. Do
    -- not discard those rows by filtering for client backends in WHERE.
    SELECT count(*) FILTER (WHERE xact_start IS NOT NULL) AS other_tx,
           count(*) FILTER (WHERE wait_event_type = 'Lock') AS lock_waiters,
           count(*) FILTER (WHERE state = 'active') AS active,
           count(*) FILTER (WHERE backend_type IS DISTINCT FROM 'client backend'
                               OR state IS NULL OR state NOT IN ('active', 'idle')) AS unknown_sessions,
           (SELECT count(*) FROM pg_prepared_xacts WHERE database = current_database()) AS prepared
    FROM pg_stat_activity
    WHERE datname = current_database() AND pid <> pg_backend_pid()
)
SELECT json_build_object(
    'beijing', to_char(now() AT TIME ZONE 'Asia/Shanghai', 'YYYY-MM-DD HH24:MI:SS'),
    'primary', NOT pg_is_in_recovery(),
    'lease_v3', row_to_json(n), 'lease_v4', row_to_json(w),
    'verification', row_to_json(jobs), 'deliveries', row_to_json(v),
    'other', row_to_json(objects), 'sessions', row_to_json(sessions),
    'decision', CASE
        WHEN pg_is_in_recovery() OR objects.baseline_count <> 1 THEN 'STOP_TARGET'
        WHEN n.no_expiry + w.no_expiry + n.inconsistent + w.inconsistent
             + jobs.inconsistent + v.unknown_state > 0 THEN 'STOP_INCONSISTENT'
        WHEN n.active + w.active + jobs.incomplete + v.dispatched + v.pending
             + objects.retries + objects.guards + objects.open_contributions > 0 THEN 'STOP_IN_FLIGHT'
        WHEN n.expired + w.expired > 0 THEN 'REVIEW_EXPIRED'
        WHEN sessions.other_tx + sessions.lock_waiters + sessions.active
             + sessions.unknown_sessions + sessions.prepared > 0 THEN 'REVIEW_SESSIONS'
        ELSE 'QUIET_SAMPLE_ONLY'
    END
)
FROM n, w, jobs, v, objects, sessions;
ROLLBACK;
