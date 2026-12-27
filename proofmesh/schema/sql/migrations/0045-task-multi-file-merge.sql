ALTER TABLE tasks
    ADD COLUMN IF NOT EXISTS merge_mode TEXT NOT NULL DEFAULT 'single_file'
        CHECK (merge_mode IN ('single_file', 'multi_file'));
ALTER TABLE tasks
    ADD COLUMN IF NOT EXISTS merged_manifest_json TEXT;
