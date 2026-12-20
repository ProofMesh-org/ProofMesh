-- Generic project-scoped knowledge entries. Research benches share one
-- resource and query contract; no bench-specific columns are required.
CREATE TABLE IF NOT EXISTS pm_knowledge_entries (
    project_id TEXT NOT NULL REFERENCES pm_projects,
    entry_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    content TEXT NOT NULL,
    tags TEXT[] NOT NULL DEFAULT '{}'::text[],
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb
        CHECK (jsonb_typeof(metadata) = 'object'),
    created_by TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    search_vector tsvector GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', coalesce(title, '')), 'A') ||
        setweight(to_tsvector('simple', coalesce(content, '')), 'B')
    ) STORED,
    PRIMARY KEY (project_id, entry_id),
    CHECK (char_length(entry_id) BETWEEN 1 AND 128),
    CHECK (char_length(kind) BETWEEN 1 AND 64),
    CHECK (char_length(title) BETWEEN 1 AND 512),
    CHECK (octet_length(content) BETWEEN 1 AND 65536),
    CHECK (cardinality(tags) <= 32)
);

CREATE INDEX IF NOT EXISTS pm_knowledge_entries_search
    ON pm_knowledge_entries USING GIN (search_vector);
CREATE INDEX IF NOT EXISTS pm_knowledge_entries_project_kind
    ON pm_knowledge_entries (project_id, kind, entry_id);
