
CREATE TABLE IF NOT EXISTS host_maintenance (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK(enabled IN (0,1)),
    updated_at DOUBLE PRECISION NOT NULL DEFAULT 0
);
