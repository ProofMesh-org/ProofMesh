-- Restricted computation never confers a trusted verifier role. Invalidate
-- authorizations at the source, including role changes by older Host builds.
ALTER TABLE github_members
    ADD COLUMN formal_generation BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN formal_quarantined BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE member_tokens ADD COLUMN formal_generation BIGINT NOT NULL DEFAULT 1;

CREATE FUNCTION pm_bump_formal_generation() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.formal_generation := OLD.formal_generation + 1;
    RETURN NEW;
END
$$;

CREATE TRIGGER formal_membership_changed BEFORE UPDATE ON github_members
    FOR EACH ROW WHEN (
        (OLD.member_id, OLD.roles, OLD.formal_quarantined) IS DISTINCT FROM
        (NEW.member_id, NEW.roles, NEW.formal_quarantined))
    EXECUTE FUNCTION pm_bump_formal_generation();
CREATE TRIGGER formal_pat_changed BEFORE UPDATE ON member_tokens
    FOR EACH ROW WHEN (
        (OLD.member_id, OLD.token_hash, OLD.roles, OLD.role, OLD.revoked_at, OLD.expires_at)
        IS DISTINCT FROM
        (NEW.member_id, NEW.token_hash, NEW.roles, NEW.role, NEW.revoked_at, NEW.expires_at))
    EXECUTE FUNCTION pm_bump_formal_generation();

-- Only one live binding per PAT. Rotation always advances the public generation,
-- even if a worker returns to an earlier scope.
CREATE TABLE formal_compute_permits (
    token_id TEXT PRIMARY KEY,
    permit_id TEXT UNIQUE NOT NULL DEFAULT gen_random_uuid()::text,
    center_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    worker_id TEXT NOT NULL,
    scope TEXT NOT NULL CHECK (scope ~ '^[a-f0-9]{64}$'),
    generation BIGINT GENERATED ALWAYS AS IDENTITY,
    auth_generation BIGINT NOT NULL,
    expires_at BIGINT NOT NULL
);

-- Keep the immutable decision independent of job retention so a lost reply
-- remains replayable after settlement. The lease is the Edge lease, not the
-- submitter's Host node lease. A denied execution cannot be reinterpreted.
CREATE TABLE formal_compute_decisions (
    decision_id TEXT PRIMARY KEY DEFAULT gen_random_uuid()::text,
    job_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    lease_id TEXT NOT NULL,
    request JSONB NOT NULL,
    approved BOOLEAN NOT NULL,
    decided_at DOUBLE PRECISION NOT NULL,
    UNIQUE (request_id, lease_id)
);
CREATE UNIQUE INDEX formal_compute_one_winner
    ON formal_compute_decisions (job_id) WHERE approved;

-- A lost enqueue ACK leaves verifier_request_id as pending-*. The frozen
-- envelope already owns the actual verifier request id.
CREATE UNIQUE INDEX formal_compute_request
    ON external_verification_jobs (pm_json_text(verifier_request_json, '$.request_id'))
    WHERE operation = 'submit_proof' AND verifier_channel = 'pmev'
      AND pm_json_text(verifier_request_json, '$.request_id') LIKE 'pmformal-%';
