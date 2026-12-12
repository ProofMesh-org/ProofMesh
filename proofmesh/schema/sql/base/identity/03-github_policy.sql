CREATE TABLE IF NOT EXISTS github_policy (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), legacy_deadline DOUBLE PRECISION
);
