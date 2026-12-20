ALTER TABLE pm_projects
    ADD COLUMN IF NOT EXISTS visibility TEXT NOT NULL DEFAULT 'private'
    CHECK (visibility IN ('public', 'private'));
CREATE INDEX IF NOT EXISTS pm_projects_public_id
    ON pm_projects (project_id) WHERE visibility = 'public';
