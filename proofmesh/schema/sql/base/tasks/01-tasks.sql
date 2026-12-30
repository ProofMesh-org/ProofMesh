CREATE TABLE IF NOT EXISTS tasks (
    task_id TEXT PRIMARY KEY, module_name TEXT NOT NULL, frozen_statement TEXT NOT NULL,
    imports TEXT NOT NULL, backend TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'ACTIVE',
    merged_source TEXT, merge_error TEXT, merge_version INTEGER NOT NULL DEFAULT 0,
    merge_mode TEXT NOT NULL DEFAULT 'single_file' CHECK(merge_mode IN ('single_file','multi_file')),
    single_file_recovery BOOLEAN NOT NULL DEFAULT FALSE
        CHECK (NOT single_file_recovery OR merge_mode = 'single_file'),
    merged_manifest_json TEXT,
    allowed_imports TEXT NOT NULL DEFAULT '[]', trusted_module_versions TEXT NOT NULL DEFAULT '{}',
    shared_prelude TEXT NOT NULL DEFAULT '', overlay_pins TEXT NOT NULL DEFAULT '{}',
    owner_planner TEXT, co_planners TEXT NOT NULL DEFAULT '[]',
    priority INTEGER NOT NULL DEFAULT 10 CHECK(priority BETWEEN 1 AND 100), tags TEXT NOT NULL DEFAULT '[]',
    dispatch_enabled INTEGER NOT NULL DEFAULT 1 CHECK(dispatch_enabled IN (0,1))
);
