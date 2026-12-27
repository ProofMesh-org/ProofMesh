-- Migration 0039 (#1017 / #1124): Replace legacy goldbach:catalogue-paused task tag
-- with generic tasks.pause_reason and explicit dispatch_enabled = 0.
ALTER TABLE tasks ADD COLUMN IF NOT EXISTS pause_reason TEXT;

UPDATE tasks
SET dispatch_enabled = 0,
    pause_reason = COALESCE(NULLIF(pause_reason, ''), 'catalogue_paused'),
    tags = (pm_json_extract_jsonb(tags, '$') - 'goldbach:catalogue-paused')::text
WHERE jsonb_typeof(pm_json_extract_jsonb(tags, '$')) = 'array'
  AND pm_json_extract_jsonb(tags, '$') ? 'goldbach:catalogue-paused';
