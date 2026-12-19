-- One row per accepted attempt. Legacy readers retain their result and digest
-- columns. A retry can be identified even after a vote clears the job owner.
CREATE TABLE IF NOT EXISTS verification_attempt_receipts (
    job_id TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    claim_key BYTEA UNIQUE,
    claim_scope BYTEA,
    report_hash BYTEA,
    PRIMARY KEY (job_id, epoch),
    FOREIGN KEY (job_id, epoch) REFERENCES verification_attempts(job_id, epoch) ON DELETE CASCADE,
    CHECK ((claim_key IS NULL) = (claim_scope IS NULL)),
    CHECK (claim_key IS NOT NULL OR report_hash IS NOT NULL)
);
