-- Keep the envelope independent of job retention. A refund is never a receipt.
CREATE TABLE IF NOT EXISTS external_verifier_followup (
    job_id TEXT PRIMARY KEY,
    request_json TEXT NOT NULL,
    operation TEXT NOT NULL CHECK (operation IN ('submit_proof', 'verify_draft')),
    acknowledged BOOLEAN NOT NULL,
    refunded BOOLEAN NOT NULL,
    late BOOLEAN NOT NULL,
    status TEXT CHECK (status IN ('passed', 'failed', 'error', 'unsent')),
    received_at DOUBLE PRECISION,
    result_sha256 TEXT,
    next_attempt_at DOUBLE PRECISION,
    attempts INTEGER NOT NULL DEFAULT 0,
    notified_at DOUBLE PRECISION,
    CHECK (late OR status IS NOT NULL),
    CHECK (status <> 'unsent' OR (late AND NOT acknowledged AND next_attempt_at IS NULL)),
    CHECK ((status IS NULL) = (received_at IS NULL)),
    CHECK ((status IS NULL) = (result_sha256 IS NULL)),
    CHECK (notified_at IS NULL OR (status IS NOT NULL AND next_attempt_at IS NULL))
);
CREATE INDEX IF NOT EXISTS external_verifier_followup_due
    ON external_verifier_followup ((status IS NOT NULL), next_attempt_at, job_id)
    WHERE next_attempt_at IS NOT NULL;
