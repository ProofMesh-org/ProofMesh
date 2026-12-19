-- #725 B-batch E1 (#826): server-side closeout delivery ledger.
--
-- Mirrors the Closeout A local shared-ledger delivery records (project / task /
-- target version / direction / input fingerprint) with server-enforced
-- idempotency: one delivery receipt per (work_id, epoch, member_id), plus an
-- append-only audit trail for every review / retract decision. The original
-- task and exploration lease tables remain authoritative for proof-tree writes.

CREATE TABLE IF NOT EXISTS research_closeout_deliveries (
    delivery_id BIGSERIAL PRIMARY KEY,
    project_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    target_version BIGINT NOT NULL CHECK (target_version >= 0),
    direction TEXT NOT NULL,
    input_fingerprint TEXT NOT NULL,
    attempt_purpose TEXT NOT NULL,
    work_id BIGINT NOT NULL CHECK (work_id > 0),
    member_id TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    epoch BIGINT NOT NULL CHECK (epoch > 0),
    event_ids JSONB NOT NULL DEFAULT '[]'::jsonb,
    status TEXT NOT NULL DEFAULT 'delivered_pending_review'
        CHECK (status IN ('delivered_pending_review', 'accepted', 'repair', 'disputed', 'retracted')),
    created_at DOUBLE PRECISION NOT NULL,
    updated_at DOUBLE PRECISION NOT NULL,
    UNIQUE (work_id, epoch, member_id)
);

CREATE INDEX IF NOT EXISTS research_closeout_deliveries_fp_idx
    ON research_closeout_deliveries
    (project_id, task_id, target_version, direction, input_fingerprint);

CREATE INDEX IF NOT EXISTS research_closeout_deliveries_member_idx
    ON research_closeout_deliveries (project_id, task_id, member_id);

CREATE TABLE IF NOT EXISTS research_closeout_delivery_events (
    event_id BIGSERIAL PRIMARY KEY,
    delivery_id BIGINT NOT NULL
        REFERENCES research_closeout_deliveries(delivery_id) ON DELETE CASCADE,
    actor_member TEXT NOT NULL,
    actor_role TEXT NOT NULL,
    action TEXT NOT NULL
        CHECK (action IN ('submitted', 'accepted', 'repair', 'disputed', 'retracted')),
    note TEXT NOT NULL DEFAULT '',
    created_at DOUBLE PRECISION NOT NULL
);

CREATE INDEX IF NOT EXISTS research_closeout_delivery_events_delivery_idx
    ON research_closeout_delivery_events (delivery_id, event_id);
