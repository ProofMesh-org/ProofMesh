-- Migration 0019 (#876): move participant budget cleanup from BEFORE UPDATE trigger
-- into explicit Rust transaction SQL across all 13 node release/transition writers.
DROP TRIGGER IF EXISTS clear_participant_budget ON nodes;
DROP FUNCTION IF EXISTS pm_trg_clear_participant_budget();
