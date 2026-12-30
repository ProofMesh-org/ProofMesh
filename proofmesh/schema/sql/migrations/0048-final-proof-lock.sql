-- The referenced job owns the immutable submission identity and payload.
-- VERIFYING is outside every lease expiry, takeover and ordinary write path.
ALTER TABLE external_verification_jobs
    ADD COLUMN quota_released_at DOUBLE PRECISION,
    ADD COLUMN unconfirmed_since DOUBLE PRECISION,
    ADD COLUMN unconfirmed_probes INTEGER NOT NULL DEFAULT 0,
    ADD CONSTRAINT final_quota_ack CHECK (quota_released_at IS NULL OR
        (operation = 'submit_proof' AND verifier_target = 'trusted'
         AND btrim(verifier_request_id) <> '' AND verifier_request_id NOT LIKE 'pending-%'));

ALTER TABLE nodes DROP CONSTRAINT nodes_status_check,
    ADD COLUMN verifying_job_id TEXT REFERENCES external_verification_jobs(job_id)
        DEFERRABLE INITIALLY DEFERRED,
    ADD CONSTRAINT nodes_status_check CHECK (status IN
        ('OPEN','LEASED','VERIFYING','DECOMPOSED','VERIFIED','NEEDS_REPLAN','PRUNED')),
    ADD CONSTRAINT verifying_owner CHECK ((status = 'VERIFYING') = (verifying_job_id IS NOT NULL));

CREATE UNIQUE INDEX nodes_verifying_job ON nodes(verifying_job_id)
    WHERE verifying_job_id IS NOT NULL;

-- Adopt live pre-upgrade work only. Prefer an acknowledged submission if
-- older hosts admitted multiple finals. Other receipts cannot inherit its lock.
WITH live AS (
    SELECT DISTINCT ON (n.node_id) n.node_id, j.job_id
    FROM nodes n JOIN external_verification_jobs j USING (node_id, task_id, lease_epoch)
    WHERE n.status = 'LEASED' AND n.lease_expires_at > extract(epoch FROM now())
      AND n.version = j.node_version AND n.claimed_by = j.agent_id
      AND j.operation = 'submit_proof' AND j.pending AND j.verifier_target = 'trusted'
    ORDER BY n.node_id, (j.verifier_request_id LIKE 'pending-%'), j.created_at, j.job_id
)
UPDATE nodes n SET status = 'VERIFYING', verifying_job_id = live.job_id
FROM live WHERE n.node_id = live.node_id;

-- One projection for member limits, single-instance capacity and personal views.
-- Only ordinary leases age out. Return released jobs too for the activity view.
CREATE VIEW proof_quota AS
    SELECT claimed_by, node_id, lease_expires_at AS quota_until, NULL::text AS job_id,
           false AS released
    FROM nodes WHERE status = 'LEASED'
    UNION ALL
    SELECT n.claimed_by, n.node_id, 'Infinity'::double precision, j.job_id,
           j.quota_released_at IS NOT NULL
    FROM nodes n JOIN external_verification_jobs j ON n.verifying_job_id = j.job_id
    WHERE n.status = 'VERIFYING';
