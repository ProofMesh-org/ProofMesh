-- Preserve unknown creation time for existing nodes. New nodes have a stable
-- age independent of when a member first requests a quote.
ALTER TABLE nodes ADD COLUMN points_created_at DOUBLE PRECISION;
ALTER TABLE nodes ALTER COLUMN points_created_at
    SET DEFAULT EXTRACT(EPOCH FROM clock_timestamp());
CREATE INDEX points_quote_finished_proof_jobs
    ON external_verification_jobs(node_id, node_version, created_at)
    WHERE operation = 'submit_proof' AND NOT pending;
