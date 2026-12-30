-- Migration 26123031: PMEV grayscale channel, zstd-compressed DAG/large single-file
-- dispatch payload (`payload_zst`), compact JSONB metadata (`payload_meta`), and
-- partial index for O(1) in-flight PMEV large-job & global DAG concurrency checks.
-- Settlement (`complete_external_job` / `commit_verified_proof_and_complete_job`)
-- clears `payload_zst = NULL` in the same PostgreSQL transaction so settled rows
-- retain zero multi-megabyte residue on disk.

ALTER TABLE external_verification_jobs
    ADD COLUMN IF NOT EXISTS verifier_channel TEXT NOT NULL DEFAULT 'default'
        CHECK (verifier_channel IN ('default', 'pmev')),
    ADD COLUMN IF NOT EXISTS payload_zst BYTEA,
    ADD COLUMN IF NOT EXISTS payload_meta JSONB;

CREATE INDEX IF NOT EXISTS idx_ext_verif_jobs_pmev_pending
    ON external_verification_jobs (member_id, updated_at)
    WHERE pending = TRUE AND verifier_channel = 'pmev';
