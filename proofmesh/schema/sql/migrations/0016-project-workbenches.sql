-- 0013..0015 belong to the archived research branch. This pilot is additive:
-- no dependency on its schema, and no writes to the v3 task/worker tables.
CREATE TABLE IF NOT EXISTS pm_projects (
    project_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    members TEXT[] NOT NULL CHECK (cardinality(members) <= 128),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

-- Versions are immutable within a project. No global bench name reservation.
CREATE TABLE IF NOT EXISTS pm_bench_manifests (
    project_id TEXT NOT NULL REFERENCES pm_projects,
    bench_id TEXT NOT NULL,
    version TEXT NOT NULL,
    manifest JSONB NOT NULL CHECK (jsonb_typeof(manifest) = 'object'),
    PRIMARY KEY (project_id, bench_id, version)
);

CREATE TABLE IF NOT EXISTS pm_project_benches (
    project_id TEXT NOT NULL,
    bench_id TEXT NOT NULL,
    manifest_version TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision > 0),
    enabled BOOLEAN NOT NULL,
    PRIMARY KEY (project_id, bench_id),
    FOREIGN KEY (project_id, bench_id, manifest_version)
        REFERENCES pm_bench_manifests
);

-- A single current lease lives on its work row. Epoch survives release.
CREATE TABLE IF NOT EXISTS pm_work_items (
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    bench_id TEXT NOT NULL,
    manifest_version TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    spec JSONB NOT NULL CHECK (jsonb_typeof(spec) = 'object'),
    created_by TEXT NOT NULL,
    version BIGINT NOT NULL DEFAULT 1 CHECK (version > 0),
    status TEXT NOT NULL DEFAULT 'OPEN'
        CHECK (status IN ('OPEN','LEASED','SUBMITTED','ACCEPTED')),
    lease_epoch BIGINT NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0),
    holder_id TEXT,
    expires_at TIMESTAMPTZ,
    source_delivery_id TEXT,
    source_version BIGINT,
    PRIMARY KEY (project_id, work_id),
    FOREIGN KEY (project_id, bench_id) REFERENCES pm_project_benches,
    FOREIGN KEY (project_id, bench_id, manifest_version) REFERENCES pm_bench_manifests,
    CHECK ((holder_id IS NOT NULL) = (status = 'LEASED')),
    CHECK ((expires_at IS NOT NULL) = (status = 'LEASED')),
    CHECK ((source_delivery_id IS NULL) = (source_version IS NULL)),
    UNIQUE (project_id, source_delivery_id, source_version, bench_id, kind)
);

CREATE TABLE IF NOT EXISTS pm_deliveries (
    project_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL DEFAULT gen_random_uuid()::text,
    work_id TEXT NOT NULL,
    version BIGINT NOT NULL CHECK (version > 0),
    author_id TEXT NOT NULL,
    lease_epoch BIGINT NOT NULL CHECK (lease_epoch > 0),
    request_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    input_fingerprint TEXT NOT NULL,
    config_sha256 TEXT NOT NULL CHECK (config_sha256 ~ '^[0-9a-f]{64}$'),
    evidence_level TEXT NOT NULL,
    content TEXT NOT NULL,
    content_sha256 TEXT NOT NULL CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
    review_status TEXT NOT NULL DEFAULT 'pending'
        CHECK (review_status IN ('pending','accepted','needs_revision')),
    reviewer_id TEXT CHECK (reviewer_id <> author_id),
    review_note TEXT,
    PRIMARY KEY (project_id, delivery_id),
    UNIQUE (project_id, delivery_id, version),
    UNIQUE (project_id, work_id, version),
    UNIQUE (project_id, work_id, author_id, request_id),
    FOREIGN KEY (project_id, work_id) REFERENCES pm_work_items,
    CHECK ((review_status = 'pending') = (reviewer_id IS NULL)),
    CHECK ((review_status = 'pending') = (review_note IS NULL))
);

-- Complete the cycle only after both tables exist, including on migration replay.
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_constraint WHERE conrelid = 'pm_work_items'::regclass
                    AND conname = 'pm_work_source_fk') THEN
        ALTER TABLE pm_work_items ADD CONSTRAINT pm_work_source_fk
            FOREIGN KEY (project_id, source_delivery_id, source_version)
            REFERENCES pm_deliveries (project_id, delivery_id, version);
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS pm_work_events (
    event_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    work_version BIGINT NOT NULL,
    lease_epoch BIGINT NOT NULL,
    delivery_id TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY (project_id, work_id) REFERENCES pm_work_items,
    FOREIGN KEY (project_id, delivery_id) REFERENCES pm_deliveries
);
CREATE INDEX IF NOT EXISTS pm_work_events_timeline
    ON pm_work_events (project_id, work_id, event_id DESC);
