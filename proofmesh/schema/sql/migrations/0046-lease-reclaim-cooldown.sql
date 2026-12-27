-- One slot per node. Claims replace the member and clear the release time.
-- Keep both values on the row locked by direct and SKIP LOCKED claims.
ALTER TABLE nodes
    ADD COLUMN IF NOT EXISTS lease_member_key TEXT,
    ADD COLUMN IF NOT EXISTS lease_released_at DOUBLE PRECISION;

-- Preserve authenticated identity for leases spanning the upgrade. As in
-- 0006, use the agent prefix only for legacy leases without a session.
UPDATE nodes n
SET lease_member_key = COALESCE((
    SELECT s.member_key FROM contribution_sessions s
    WHERE s.node_id = n.node_id AND s.lease_epoch = n.lease_epoch
      AND s.outcome = 'ACTIVE' AND s.agent_id = n.claimed_by
    ORDER BY s.session_id DESC LIMIT 1
), btrim(split_part(n.claimed_by, ':', 1)))
WHERE n.status = 'LEASED' AND n.lease_member_key IS NULL AND n.claimed_by IS NOT NULL;
