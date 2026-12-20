-- Migration 0020 (#876): move node_summary_changes maintenance from triggers
-- into explicit Rust transaction SQL across all nodes and negative_cache writers.
DROP TRIGGER IF EXISTS summary_on_insert ON nodes;
DROP TRIGGER IF EXISTS summary_on_update ON nodes;
DROP TRIGGER IF EXISTS summary_on_failure ON negative_cache;
DROP TRIGGER IF EXISTS summary_on_failure_update ON negative_cache;
DROP FUNCTION IF EXISTS pm_trg_summary_on_node_insert();
DROP FUNCTION IF EXISTS pm_trg_summary_on_node_update();
DROP FUNCTION IF EXISTS pm_trg_summary_on_failure();
