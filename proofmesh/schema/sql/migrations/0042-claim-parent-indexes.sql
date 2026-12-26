-- Direct claims must also detect older cross-task references. Keep the
-- task-leading indexes for task scans, edge uniqueness and reverse lookups.
-- Exclude roots without indexing frequently updated lease status.
CREATE INDEX IF NOT EXISTS nodes_by_parent
    ON nodes(parent_node_id) WHERE parent_node_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS node_edges_by_parent
    ON node_edges(parent_id);
