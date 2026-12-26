-- Gate checks need only leased nodes. Use the reclaimer's node_id order and
-- leave lease_expires_at unindexed so expiry-only renewals remain HOT-eligible.
CREATE INDEX IF NOT EXISTS nodes_leased_by_id
    ON nodes(node_id) WHERE status = 'LEASED';
