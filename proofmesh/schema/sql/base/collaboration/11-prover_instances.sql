CREATE TABLE IF NOT EXISTS prover_instances (
    member_id TEXT NOT NULL, slot INTEGER NOT NULL, agent_id TEXT NOT NULL UNIQUE,
    enabled INTEGER NOT NULL DEFAULT 1, session_hash TEXT UNIQUE, issuer_hash TEXT,
    last_seen_at DOUBLE PRECISION,
    PRIMARY KEY(member_id, slot)
);
