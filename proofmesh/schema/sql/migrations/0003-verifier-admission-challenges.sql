
        CREATE TABLE IF NOT EXISTS verifier_admission_challenges (
            challenge_id TEXT PRIMARY KEY, nonce TEXT NOT NULL, member_id TEXT NOT NULL,
            worker_id TEXT NOT NULL, baseline_id TEXT NOT NULL,
            tier TEXT NOT NULL CHECK(tier IN ('basic','heavy')), probe TEXT NOT NULL,
            expires_at DOUBLE PRECISION NOT NULL, consumed_at DOUBLE PRECISION
        );
        CREATE INDEX IF NOT EXISTS verifier_admission_challenge_expiry
            ON verifier_admission_challenges(expires_at);
    