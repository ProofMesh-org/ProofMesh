-- Migration 0030: allow decomposition glue verification operations
-- (submit_skeleton, submit_refinement) in external_verification_jobs.
ALTER TABLE external_verification_jobs
    DROP CONSTRAINT IF EXISTS external_verification_jobs_operation_check;
ALTER TABLE external_verification_jobs
    ADD CONSTRAINT external_verification_jobs_operation_check
    CHECK (operation IN ('submit_proof', 'verify_draft', 'submit_skeleton', 'submit_refinement'));
