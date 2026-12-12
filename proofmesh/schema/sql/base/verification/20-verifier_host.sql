CREATE TABLE IF NOT EXISTS verifier_host (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), mode TEXT NOT NULL, backend TEXT NOT NULL,
    worker_stale_seconds DOUBLE PRECISION NOT NULL
);
