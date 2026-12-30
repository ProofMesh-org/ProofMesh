SELECT node_id, task_id, member_key, outcome, model_id, harness, ended_at, active_seconds,
    reported_total_tokens::text AS reported_total_tokens
FROM contribution_sessions
WHERE outcome IN ('VERIFIED','DECOMPOSED')
    AND ended_at IS NOT NULL
ORDER BY ended_at DESC, session_id DESC
LIMIT 10
