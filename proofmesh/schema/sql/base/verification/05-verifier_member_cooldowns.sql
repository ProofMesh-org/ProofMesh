CREATE TABLE IF NOT EXISTS verifier_member_cooldowns (
    member_id TEXT PRIMARY KEY, until DOUBLE PRECISION, reason TEXT,
    reset_at DOUBLE PRECISION, churn_since DOUBLE PRECISION
);
