-- A refutation is a strict check of the negated leaf, never a proof of the leaf.
-- Give it its own replay key and keep the same immutable, access-controlled job.
ALTER TABLE external_verification_jobs
    DROP CONSTRAINT external_verification_jobs_operation_check;
ALTER TABLE external_verification_jobs
    ADD CONSTRAINT external_verification_jobs_operation_check
    CHECK (operation IN (
        'submit_proof', 'verify_draft', 'submit_skeleton', 'submit_refinement',
        'propose_replan', 'replan_node', 'verify_refutation'
    ));
