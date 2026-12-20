-- Migration 0027 (#876 / #1019 Cutover-4C Slice 1): drop the retired result-patrol
-- candidate queue table after converging Lean/topic patrol workflows outside the
-- generic Host kernel. Historical migrations 0001-0026 remain immutable.
DROP TABLE IF EXISTS patrol_candidates CASCADE;
