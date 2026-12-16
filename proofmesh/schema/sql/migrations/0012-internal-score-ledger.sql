-- #507 S1: internal score ledger (append-only, reversal-based rollback).
-- Sources distinguish floor / problem_pass / report / reversal so a split can
-- be traced back and reversed without deleting history.
CREATE TABLE IF NOT EXISTS internal_score_events (
    event_id TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('floor', 'problem_pass', 'report', 'reversal')),
    member_id TEXT NOT NULL CHECK (length(member_id) > 0),
    subject TEXT NOT NULL DEFAULT '',
    points DOUBLE PRECISION NOT NULL CHECK (points > '-Infinity'::double precision AND points < 'Infinity'::double precision),
    ratio_snapshot DOUBLE PRECISION CHECK (ratio_snapshot IS NULL OR (ratio_snapshot >= 0 AND ratio_snapshot <= 1)),
    reversal_of TEXT REFERENCES internal_score_events(event_id),
    idempotency_key TEXT NOT NULL CHECK (length(idempotency_key) > 0),
    created_at DOUBLE PRECISION NOT NULL CHECK (created_at >= 0 AND created_at < 'Infinity'::double precision),
    CONSTRAINT internal_score_events_idempotency_key_key UNIQUE (idempotency_key),
    CHECK ((source = 'reversal') = (reversal_of IS NOT NULL)),
    CHECK (source = 'reversal' OR points >= 0),
    CHECK (source <> 'reversal' OR points <= 0)
);
CREATE INDEX IF NOT EXISTS internal_score_events_member
    ON internal_score_events(member_id, created_at);
-- At most one reversal per original event.
CREATE UNIQUE INDEX IF NOT EXISTS internal_score_events_one_reversal
    ON internal_score_events(reversal_of) WHERE reversal_of IS NOT NULL;
-- Append-only guard: UPDATE/DELETE are rejected, and a reversal row must
-- negate the original event's member and amount. The check is enforced in the
-- database so a direct SQL writer cannot bypass the repository contract.
CREATE OR REPLACE FUNCTION internal_score_events_append_only() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    original BIGINT;
BEGIN
    IF TG_OP = 'UPDATE' OR TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'internal_score_events is append-only; use a reversal event';
    END IF;
    IF NEW.source = 'reversal' THEN
        -- Qualify with TG_TABLE_SCHEMA so a granted account cannot point the
        -- unqualified name at a decoy table via its own search_path (the 0009
        -- isolation pattern).
        EXECUTE format(
            'SELECT count(*) FROM %1$I.internal_score_events o
              WHERE o.event_id = $1 AND o.member_id = $2
                AND o.points = -$3 AND o.source <> ''reversal''',
            TG_TABLE_SCHEMA)
        INTO original
        USING NEW.reversal_of, NEW.member_id, NEW.points;
        IF COALESCE(original, 0) = 0 THEN
            RAISE EXCEPTION 'a reversal must negate a non-reversal original event (same member and amount)';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION internal_score_events_no_truncate() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'internal_score_events is append-only; TRUNCATE is not allowed';
END $$;
DROP TRIGGER IF EXISTS internal_score_events_append_only_trigger ON internal_score_events;
CREATE TRIGGER internal_score_events_append_only_trigger
    BEFORE INSERT OR UPDATE OR DELETE ON internal_score_events
    FOR EACH ROW EXECUTE FUNCTION internal_score_events_append_only();
DROP TRIGGER IF EXISTS internal_score_events_no_truncate_trigger ON internal_score_events;
CREATE TRIGGER internal_score_events_no_truncate_trigger
    BEFORE TRUNCATE ON internal_score_events
    FOR EACH STATEMENT EXECUTE FUNCTION internal_score_events_no_truncate();
