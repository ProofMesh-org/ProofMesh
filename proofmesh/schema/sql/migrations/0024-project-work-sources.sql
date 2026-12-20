-- Phase 4B: one accepted decomposition delivery may spawn several child work
-- items, and a merge work item may reference several accepted deliveries.
DO $$
DECLARE constraint_name text;
BEGIN
    SELECT c.conname INTO constraint_name
    FROM pg_constraint c
    JOIN pg_class t ON t.oid = c.conrelid
    JOIN pg_namespace n ON n.oid = t.relnamespace
    WHERE n.nspname = current_schema()
      AND t.relname = 'pm_work_items'
      AND c.contype = 'u'
      AND (
          SELECT array_agg(a.attname::text ORDER BY a.attname)
          FROM unnest(c.conkey) AS k(attnum)
          JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
      ) = ARRAY['bench_id', 'kind', 'project_id', 'source_delivery_id', 'source_version'];
    IF constraint_name IS NOT NULL THEN
        EXECUTE format('ALTER TABLE pm_work_items DROP CONSTRAINT %I', constraint_name);
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS pm_work_sources (
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    source_delivery_id TEXT NOT NULL,
    source_version BIGINT NOT NULL,
    PRIMARY KEY (project_id, work_id, source_delivery_id, source_version),
    FOREIGN KEY (project_id, work_id) REFERENCES pm_work_items ON DELETE CASCADE,
    FOREIGN KEY (project_id, source_delivery_id, source_version)
        REFERENCES pm_deliveries (project_id, delivery_id, version)
);

CREATE INDEX IF NOT EXISTS pm_work_sources_delivery
    ON pm_work_sources (project_id, source_delivery_id, source_version);

-- Backfill the legacy single-source column into the generic relation.
INSERT INTO pm_work_sources(project_id, work_id, source_delivery_id, source_version)
SELECT project_id, work_id, source_delivery_id, source_version
FROM pm_work_items
WHERE source_delivery_id IS NOT NULL AND source_version IS NOT NULL
ON CONFLICT DO NOTHING;
