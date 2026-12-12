CREATE TABLE IF NOT EXISTS verification_result_cache (
    baseline_id TEXT NOT NULL, canonical_lean_options TEXT NOT NULL, source_sha256 TEXT NOT NULL,
    result_json TEXT NOT NULL, created_at DOUBLE PRECISION NOT NULL, last_access_at DOUBLE PRECISION NOT NULL,
    seq BIGSERIAL NOT NULL,
    PRIMARY KEY(baseline_id,canonical_lean_options,source_sha256)
);
CREATE INDEX IF NOT EXISTS verification_result_cache_lru ON verification_result_cache(last_access_at);
