CREATE TABLE IF NOT EXISTS github_device_flows (
    handle_hash TEXT PRIMARY KEY,
    device_code TEXT NOT NULL,
    roles_json TEXT NOT NULL,
    expires_at DOUBLE PRECISION NOT NULL,
    next_poll_at DOUBLE PRECISION NOT NULL,
    poll_interval BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS github_device_flows_expires_idx ON github_device_flows(expires_at);
