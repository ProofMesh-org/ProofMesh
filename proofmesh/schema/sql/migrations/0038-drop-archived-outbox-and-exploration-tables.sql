-- Migration 0038 (C-052 Phase 3 / DEC-07 Option A / DEC-22 Option A):
-- Drop the retired node_event_outbox table (and remaining disabled
-- capture_verification_result trigger/function from migration 0009) and the 5
-- zero-INSERT pre-#1014 exploration_* tables after archival and Rust removal.
-- STRICTLY RETAINS internal_score_events and its append-only triggers (migration
-- 0012) for Goldbach settlement (DEC-07 Option A). Historical base DDL and
-- migrations 0001-0037 remain immutable (DEC-38 Option A).
DO $retire_outbox$
BEGIN
    EXECUTE pg_catalog.format(
        'DROP TRIGGER IF EXISTS capture_verification_result ON %I.verifications',
        current_schema()
    );
    EXECUTE pg_catalog.format(
        'DROP FUNCTION IF EXISTS %I.capture_verification_result()',
        current_schema()
    );
END;
$retire_outbox$;

DROP TABLE IF EXISTS node_event_outbox CASCADE;
DROP TABLE IF EXISTS exploration_events CASCADE;
DROP TABLE IF EXISTS exploration_grants CASCADE;
DROP TABLE IF EXISTS exploration_decisions CASCADE;
DROP TABLE IF EXISTS explorations CASCADE;
DROP TABLE IF EXISTS exploration_settings CASCADE;
