-- #725 B-batch E1 (#826, #833 §2.7): extended server-side closeout ledger.
--
-- Builds incrementally on 0013-research-closeout-ledger.sql and
-- 0014-research-closeout-hardening.sql (which already added nullable
-- `research_closeout_deliveries.supersedes_delivery_id`):
--   * `research_closeout_review_assignments`: explicit reviewer assignments and
--     pending review queue (allows assigned non-author provers to review).
--   * `research_contribution_receipts`: append-only, reversal-based research
--     contribution receipts — strictly separate from `internal_score_events`
--     so proof-score balances never overlap with closeout review/aux credit.
--   * `research_aux_tasks` + `research_aux_events`: persistent auxiliary work
--     items with monotonic `lease_epoch` for atomic CAS claiming and an
--     append-only audit trail.
--   * `research_project_subscriptions`: passive per-member project subscriptions
--     (never trigger claims or model calls).
--   * `research_inbox_items`: persistent, deduplicated, cursor-paginated inbox
--     with deadline escalation.
--   * `research_reactivation_suggestions` + `research_reactivation_routes`:
--     idempotent E3 `ReactivationSuggestion` storage indexed by
--     `(project_id, task_id, target_version)`.

CREATE TABLE IF NOT EXISTS research_closeout_review_assignments (
    assignment_id BIGSERIAL PRIMARY KEY,
    delivery_id BIGINT NOT NULL
        REFERENCES research_closeout_deliveries(delivery_id) ON DELETE RESTRICT,
    reviewer_member TEXT NOT NULL CHECK (length(btrim(reviewer_member)) > 0),
    assigned_by TEXT NOT NULL CHECK (length(btrim(assigned_by)) > 0),
    status TEXT NOT NULL CHECK (status IN ('assigned', 'completed', 'released')),
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    updated_at DOUBLE PRECISION NOT NULL CHECK (
        updated_at >= 0 AND updated_at < 'Infinity'::double precision
    )
);

CREATE UNIQUE INDEX IF NOT EXISTS rcra_active_delivery_reviewer_idx
    ON research_closeout_review_assignments (delivery_id, reviewer_member)
    WHERE status = 'assigned';

CREATE INDEX IF NOT EXISTS rcra_reviewer_queue_idx
    ON research_closeout_review_assignments (reviewer_member, status, delivery_id);

CREATE TABLE IF NOT EXISTS research_contribution_receipts (
    receipt_id TEXT PRIMARY KEY CHECK (length(btrim(receipt_id)) > 0),
    project_id TEXT NOT NULL CHECK (length(btrim(project_id)) > 0),
    task_id TEXT NOT NULL CHECK (length(btrim(task_id)) > 0),
    delivery_id BIGINT
        REFERENCES research_closeout_deliveries(delivery_id) ON DELETE RESTRICT,
    member_id TEXT NOT NULL CHECK (length(btrim(member_id)) > 0),
    kind TEXT NOT NULL CHECK (
        kind IN ('delivery_accepted', 'review_completed', 'aux_accepted', 'reversal')
    ),
    units INTEGER NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    reversal_of TEXT
        REFERENCES research_contribution_receipts(receipt_id) ON DELETE RESTRICT,
    idempotency_key TEXT NOT NULL UNIQUE CHECK (length(btrim(idempotency_key)) > 0),
    issued_by TEXT NOT NULL CHECK (length(btrim(issued_by)) > 0),
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    CHECK ((kind = 'reversal') = (reversal_of IS NOT NULL)),
    CHECK (kind = 'reversal' OR units > 0),
    CHECK (kind <> 'reversal' OR units < 0)
);

CREATE UNIQUE INDEX IF NOT EXISTS rcr_one_reversal_idx
    ON research_contribution_receipts (reversal_of)
    WHERE reversal_of IS NOT NULL;

CREATE INDEX IF NOT EXISTS rcr_scope_member_idx
    ON research_contribution_receipts (project_id, task_id, member_id, receipt_id);

CREATE OR REPLACE FUNCTION research_contribution_receipts_append_only()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    original BIGINT;
BEGIN
    IF TG_OP = 'UPDATE' OR TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'research_contribution_receipts is append-only; use a reversal receipt';
    END IF;
    IF NEW.kind = 'reversal' THEN
        EXECUTE format(
            'SELECT count(*) FROM %1$I.research_contribution_receipts o
              WHERE o.receipt_id = $1
                AND o.project_id = $2
                AND o.task_id = $3
                AND o.member_id = $4
                AND o.units = -$5
                AND o.kind <> ''reversal''',
            TG_TABLE_SCHEMA
        )
        INTO original
        USING NEW.reversal_of, NEW.project_id, NEW.task_id, NEW.member_id, NEW.units;
        IF COALESCE(original, 0) = 0 THEN
            RAISE EXCEPTION 'a reversal receipt must negate a non-reversal original receipt (same scope, member and units)';
        END IF;
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION research_contribution_receipts_no_truncate()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'research_contribution_receipts is append-only; TRUNCATE is not allowed';
END $$;

DROP TRIGGER IF EXISTS research_contribution_receipts_append_only_trigger
    ON research_contribution_receipts;
CREATE TRIGGER research_contribution_receipts_append_only_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON research_contribution_receipts
    FOR EACH ROW EXECUTE FUNCTION research_contribution_receipts_append_only();

DROP TRIGGER IF EXISTS research_contribution_receipts_no_truncate_trigger
    ON research_contribution_receipts;
CREATE TRIGGER research_contribution_receipts_no_truncate_trigger
    BEFORE TRUNCATE ON research_contribution_receipts
    FOR EACH STATEMENT EXECUTE FUNCTION research_contribution_receipts_no_truncate();

CREATE TABLE IF NOT EXISTS research_aux_tasks (
    aux_id TEXT PRIMARY KEY CHECK (length(btrim(aux_id)) > 0),
    project_id TEXT NOT NULL CHECK (length(btrim(project_id)) > 0),
    task_id TEXT NOT NULL CHECK (length(btrim(task_id)) > 0),
    kind TEXT NOT NULL CHECK (length(btrim(kind)) > 0),
    input_snapshot TEXT NOT NULL DEFAULT '',
    state TEXT NOT NULL CHECK (
        state IN ('open', 'claimed', 'handed_off', 'submitted', 'accepted', 'cancelled', 'expired')
    ),
    created_by TEXT NOT NULL CHECK (length(btrim(created_by)) > 0),
    lease_member TEXT,
    lease_instance TEXT,
    lease_epoch BIGINT NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0),
    lease_expires_at DOUBLE PRECISION CHECK (
        lease_expires_at IS NULL
        OR (lease_expires_at >= 0 AND lease_expires_at < 'Infinity'::double precision)
    ),
    result JSONB,
    handoff_note TEXT,
    reviewer_member TEXT,
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    updated_at DOUBLE PRECISION NOT NULL CHECK (
        updated_at >= 0 AND updated_at < 'Infinity'::double precision
    )
);

CREATE INDEX IF NOT EXISTS rat_scope_state_idx
    ON research_aux_tasks (project_id, task_id, state, aux_id);

CREATE TABLE IF NOT EXISTS research_aux_events (
    event_id BIGSERIAL PRIMARY KEY,
    aux_id TEXT NOT NULL REFERENCES research_aux_tasks(aux_id) ON DELETE RESTRICT,
    actor_member TEXT NOT NULL CHECK (length(btrim(actor_member)) > 0),
    actor_instance TEXT NOT NULL DEFAULT '',
    action TEXT NOT NULL CHECK (length(btrim(action)) > 0),
    lease_epoch BIGINT NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0),
    note TEXT NOT NULL DEFAULT '',
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    )
);

CREATE INDEX IF NOT EXISTS rae_aux_event_idx
    ON research_aux_events (aux_id, event_id);

CREATE OR REPLACE FUNCTION research_aux_events_append_only()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'research_aux_events is append-only; UPDATE and DELETE are not allowed';
END $$;

CREATE OR REPLACE FUNCTION research_aux_events_no_truncate()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'research_aux_events is append-only; TRUNCATE is not allowed';
END $$;

DROP TRIGGER IF EXISTS research_aux_events_append_only_trigger ON research_aux_events;
CREATE TRIGGER research_aux_events_append_only_trigger
    BEFORE UPDATE OR DELETE ON research_aux_events
    FOR EACH ROW EXECUTE FUNCTION research_aux_events_append_only();

DROP TRIGGER IF EXISTS research_aux_events_no_truncate_trigger ON research_aux_events;
CREATE TRIGGER research_aux_events_no_truncate_trigger
    BEFORE TRUNCATE ON research_aux_events
    FOR EACH STATEMENT EXECUTE FUNCTION research_aux_events_no_truncate();

CREATE TABLE IF NOT EXISTS research_project_subscriptions (
    project_id TEXT NOT NULL CHECK (length(btrim(project_id)) > 0),
    member_id TEXT NOT NULL CHECK (length(btrim(member_id)) > 0),
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    PRIMARY KEY (project_id, member_id)
);

CREATE INDEX IF NOT EXISTS rps_member_idx
    ON research_project_subscriptions (member_id, project_id);

CREATE TABLE IF NOT EXISTS research_inbox_items (
    inbox_id BIGSERIAL PRIMARY KEY,
    project_id TEXT NOT NULL CHECK (length(btrim(project_id)) > 0),
    task_id TEXT NOT NULL CHECK (length(btrim(task_id)) > 0),
    recipient_member TEXT NOT NULL CHECK (length(btrim(recipient_member)) > 0),
    recipient_instance TEXT NOT NULL CHECK (length(btrim(recipient_instance)) > 0),
    event_id BIGINT NOT NULL CHECK (event_id > 0),
    work_id BIGINT,
    kind TEXT NOT NULL CHECK (length(btrim(kind)) > 0),
    payload JSONB NOT NULL DEFAULT '{}'::jsonb,
    status TEXT NOT NULL CHECK (
        status IN ('pending', 'fetched', 'acked', 'decided', 'escalated')
    ),
    due_at DOUBLE PRECISION CHECK (
        due_at IS NULL OR (due_at >= 0 AND due_at < 'Infinity'::double precision)
    ),
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    updated_at DOUBLE PRECISION NOT NULL CHECK (
        updated_at >= 0 AND updated_at < 'Infinity'::double precision
    ),
    UNIQUE (recipient_member, recipient_instance, event_id)
);

CREATE INDEX IF NOT EXISTS rii_recipient_cursor_idx
    ON research_inbox_items (recipient_member, recipient_instance, inbox_id);

CREATE INDEX IF NOT EXISTS rii_due_idx
    ON research_inbox_items (status, due_at)
    WHERE due_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS research_reactivation_suggestions (
    suggestion_id TEXT PRIMARY KEY CHECK (length(btrim(suggestion_id)) > 0),
    event_id TEXT NOT NULL CHECK (length(btrim(event_id)) > 0),
    entry_id TEXT NOT NULL CHECK (length(btrim(entry_id)) > 0),
    module TEXT NOT NULL CHECK (length(btrim(module)) > 0),
    change_kind TEXT NOT NULL CHECK (change_kind IN ('updated', 'retracted')),
    from_revision TEXT NOT NULL CHECK (length(btrim(from_revision)) > 0),
    to_revision TEXT,
    payload JSONB NOT NULL,
    created_at DOUBLE PRECISION NOT NULL CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    )
);

CREATE TABLE IF NOT EXISTS research_reactivation_routes (
    suggestion_id TEXT NOT NULL
        REFERENCES research_reactivation_suggestions(suggestion_id) ON DELETE RESTRICT,
    project_id TEXT NOT NULL CHECK (length(btrim(project_id)) > 0),
    task_id TEXT NOT NULL CHECK (length(btrim(task_id)) > 0),
    target_version BIGINT NOT NULL,
    route_id TEXT NOT NULL CHECK (length(btrim(route_id)) > 0),
    pinned_revision TEXT NOT NULL CHECK (length(btrim(pinned_revision)) > 0),
    PRIMARY KEY (suggestion_id, project_id, task_id, target_version, route_id, pinned_revision)
);

CREATE INDEX IF NOT EXISTS rrr_scope_idx
    ON research_reactivation_routes (project_id, task_id, target_version);
