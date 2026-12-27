-- Migration 0040 (#1233): lease-free replan glue checks share the durable
-- external queue. They only verify, never apply a proposal or mutate a lease.
ALTER TABLE external_verification_jobs
    DROP CONSTRAINT IF EXISTS external_verification_jobs_operation_check;
ALTER TABLE external_verification_jobs
    ADD CONSTRAINT external_verification_jobs_operation_check
    CHECK (operation IN (
        'submit_proof', 'verify_draft', 'submit_skeleton', 'submit_refinement',
        'propose_replan', 'replan_node'
    ));

-- Polling moves updated_at independently of a dispatch. Keep the recovery
-- claim separate so concurrent hosts cannot both resend a missing request.
ALTER TABLE external_verification_jobs
    ADD COLUMN IF NOT EXISTS replan_resend_at DOUBLE PRECISION;
