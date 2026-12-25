-- Migration 0036 (C-052 Phase 2a): drop write-only node_summary_changes table
-- after all Rust touch_node_summary_change* writers were removed (Wave 2).
-- Historical base DDL and migrations 0001-0035 remain immutable (DEC-38 Option A).
DROP TABLE IF EXISTS node_summary_changes CASCADE;
