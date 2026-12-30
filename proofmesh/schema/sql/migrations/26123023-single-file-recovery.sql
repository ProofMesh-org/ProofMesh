-- A strict reduction may leave the task over budget. Keep it on the
-- single-file path across later edits, leaf completions and host restarts.
ALTER TABLE tasks ADD COLUMN IF NOT EXISTS single_file_recovery BOOLEAN NOT NULL DEFAULT FALSE
    CHECK (NOT single_file_recovery OR merge_mode = 'single_file');
