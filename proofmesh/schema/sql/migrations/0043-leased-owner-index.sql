-- Bound the key size for legacy agent IDs. Multiple members can share a
-- key, so queries must also keep the full agent or literal prefix check.
-- Exclude the expiry field to keep expiry-only renewals eligible for HOT.
CREATE INDEX IF NOT EXISTS nodes_leased_by_owner
    ON nodes (left(split_part(claimed_by, ':', 1), 64))
    WHERE status = 'LEASED';
