CREATE TABLE IF NOT EXISTS node_edges (
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    parent_id TEXT NOT NULL REFERENCES nodes(node_id),
    child_id TEXT NOT NULL REFERENCES nodes(node_id),
    seq BIGSERIAL NOT NULL,
    UNIQUE(task_id, parent_id, child_id)
);
CREATE INDEX IF NOT EXISTS node_edges_reverse ON node_edges(task_id, child_id);

