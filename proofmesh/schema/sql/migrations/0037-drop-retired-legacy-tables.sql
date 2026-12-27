-- Migration 0037 (C-052 Phase 2b / C-042): drop retired legacy collaboration tables
-- (failure_evidence, proposal_attempts, submission_attempts) that have zero active
-- Rust readers or writers. failure_aggregates is retained while planner.rs and
-- nodes/overview.rs still query it. Historical base DDL and migrations 0001-0036
-- remain immutable (DEC-38 Option A).
DROP TABLE IF EXISTS failure_evidence CASCADE;
DROP TABLE IF EXISTS proposal_attempts CASCADE;
DROP TABLE IF EXISTS submission_attempts CASCADE;
