-- One read, in the same REPEATABLE READ snapshot as the report. These are
-- eligibility checks, NOT evidence of ownership. A matching login can be reused.
WITH candidates AS MATERIALIZED (
    SELECT a.legacy, a.ticket, g.github_id, g.member_id, g.login, g.joined_at, g.roles,
           retired.records
    FROM unnest($1::text[], $2::bigint[], $3::text[], $4::text[]) AS a(legacy, uid, ticket, target)
    JOIN github_members g ON g.github_id = a.uid
        AND g.member_id = coalesce(a.target, 'gh-' || a.uid::text)
    -- The old invitation flow issued tok_ records. A newer PAT, a matching
    -- display name or a session alone must never enable the alternate path.
    LEFT JOIN LATERAL (
        SELECT jsonb_agg(jsonb_build_array(t.token_id, t.created_at, t.revoked_at)
                         ORDER BY t.token_id) AS records
        FROM member_tokens t
        WHERE a.target IS NOT NULL AND t.member_id = a.legacy
          AND t.token_id ~ '^tok_[0-9a-f]{12}$' AND t.revoked_at IS NOT NULL
    ) retired ON true
    WHERE ((a.target IS NULL AND lower(g.login) = lower(a.legacy))
        OR (a.target IS NOT NULL AND retired.records IS NOT NULL
            AND (g.member_id = 'gh-' || a.uid::text OR lower(g.member_id) = lower(g.login))))
      AND btrim(g.login) <> ''
      AND NOT EXISTS (SELECT FROM github_members m WHERE lower(m.member_id) = lower(a.legacy))
      AND NOT EXISTS (SELECT FROM github_members m WHERE m.github_id <> g.github_id
          AND lower(m.login) IN (lower(a.legacy), lower(g.login), lower(g.member_id)))
      AND NOT EXISTS (SELECT FROM member_tokens t WHERE lower(t.member_id) = lower(a.legacy)
          AND t.revoked_at IS NULL
          AND (t.expires_at IS NULL OR t.expires_at > extract(epoch FROM transaction_timestamp())))
      AND NOT EXISTS (SELECT FROM prover_instances p WHERE lower(p.member_id) = lower(a.legacy)
          AND p.enabled <> 0 AND p.session_hash IS NOT NULL)
      AND NOT EXISTS (SELECT FROM nodes n WHERE n.status = 'LEASED'
          AND lower(split_part(n.claimed_by, ':', 1)) = lower(a.legacy))
      AND NOT EXISTS (SELECT FROM contribution_sessions s WHERE lower(s.member_key) = lower(a.legacy)
          AND (s.ended_at IS NULL OR s.outcome = 'ACTIVE'))
), node_scope AS (
    SELECT c.legacy, count(*) AS n,
        string_agg(encode(sha256(convert_to(jsonb_build_array(
            v.task_id, v.node_id, v.seq, v.version, v.status, v.contributor, v.parent_node_id,
            v.difficulty, v.model_id, v.harness,
            sha256(convert_to(v.statement, 'UTF8')),
            sha256(convert_to(CASE WHEN v.status = 'VERIFIED' THEN v.verified_body ELSE v.glue_proof END, 'UTF8')),
            sha256(convert_to(CASE WHEN v.status = 'VERIFIED' THEN v.verified_helpers ELSE v.glue_helpers END, 'UTF8')),
            (SELECT max(h.id) FROM node_contributor_changes h WHERE h.node_id = v.node_id)
        )::text, 'UTF8')), 'hex'), '' ORDER BY v.seq, v.node_id) AS stamps
    FROM candidates c JOIN nodes v ON split_part(v.contributor, ':', 1) = c.legacy
    WHERE v.status IN ('VERIFIED', 'DECOMPOSED')
    GROUP BY c.legacy
), session_scope AS (
    SELECT c.legacy, count(*) AS n,
        string_agg(encode(sha256(convert_to(to_jsonb(s)::text, 'UTF8')), 'hex'),
                   '' ORDER BY s.session_id) AS stamps
    FROM candidates c JOIN contribution_sessions s ON s.member_key = c.legacy
    GROUP BY c.legacy
)
SELECT c.legacy, c.member_id, c.roles, coalesce(v.n,0) AS node_count, coalesce(s.n,0) AS session_count,
    encode(sha256(convert_to((jsonb_build_array(
        'rollup-v1', current_database(), current_schema(), c.legacy, c.ticket,
        c.github_id, c.member_id, c.login, c.joined_at, v.stamps, s.stamps
    ) || CASE WHEN c.records IS NULL THEN '[]'::jsonb
              ELSE jsonb_build_array('legacy-token-v1', c.records) END)::text, 'UTF8')), 'hex') AS snapshot_sha256
FROM candidates c
LEFT JOIN node_scope v USING (legacy)
LEFT JOIN session_scope s USING (legacy)
WHERE v.n IS NOT NULL OR s.n IS NOT NULL;
