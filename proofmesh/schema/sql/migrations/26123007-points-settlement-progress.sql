CREATE TABLE IF NOT EXISTS points_settlement_progress (
    window_start TEXT PRIMARY KEY,
    roster_sha256 TEXT NOT NULL,
    next_worker INTEGER NOT NULL DEFAULT 0 CHECK (next_worker >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
