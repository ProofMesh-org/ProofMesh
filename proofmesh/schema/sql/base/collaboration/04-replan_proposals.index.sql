
CREATE INDEX IF NOT EXISTS replan_proposals_task ON replan_proposals(task_id,status,created_at DESC);
