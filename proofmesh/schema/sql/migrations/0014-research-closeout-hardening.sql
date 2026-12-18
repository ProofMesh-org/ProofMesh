-- #725 B-batch E1 (#826, #833): incremental hardening for the closeout delivery
-- ledger introduced in 0013-research-closeout-ledger.sql.
--
-- Staging applied the original 0013 before PR #827 was reverted (#832), so 0013
-- is kept byte-identical to preserve its recorded schema_migrations checksum.
-- This migration upgrades both fresh schemas (0013 -> 0014) and upgraded
-- staging schemas without losing existing rows:
--   * stores `direction_sha256` and replaces the raw `direction` B-tree index
--     (PostgreSQL B-tree tuples fail past ~2704 bytes, while `explorations`
--     directions allow up to 4096 characters);
--   * adds `review_version` for optimistic concurrency across review actions;
--   * reserves nullable `supersedes_delivery_id` for explicit repair chains;
--   * adds keyset-pagination indexes and finite/non-empty CHECK constraints
--     (`rcd_attempt_purpose_valid` is NOT VALID so any legacy row written under
--     0013 does not block rollout while every new/updated row is enforced; see
--     docs/research/CLOSEOUT_B_E1.md for post-upgrade validation);
--   * switches the audit-event FK from ON DELETE CASCADE to ON DELETE RESTRICT
--     and installs append-only + no-TRUNCATE triggers mirroring migration 0012.

ALTER TABLE research_closeout_deliveries
    ADD COLUMN IF NOT EXISTS direction_sha256 TEXT;

UPDATE research_closeout_deliveries
SET direction_sha256 = pg_catalog.encode(
    pg_catalog.sha256(pg_catalog.convert_to(direction, 'UTF8')),
    'hex'
)
WHERE direction_sha256 IS NULL;

ALTER TABLE research_closeout_deliveries
    ALTER COLUMN direction_sha256 SET NOT NULL;

ALTER TABLE research_closeout_deliveries
    ADD COLUMN IF NOT EXISTS review_version BIGINT NOT NULL DEFAULT 0;

ALTER TABLE research_closeout_deliveries
    ADD COLUMN IF NOT EXISTS supersedes_delivery_id BIGINT
        REFERENCES research_closeout_deliveries(delivery_id) ON DELETE RESTRICT;

DROP INDEX IF EXISTS research_closeout_deliveries_fp_idx;

CREATE INDEX IF NOT EXISTS research_closeout_deliveries_fp_sha_idx
    ON research_closeout_deliveries
    (project_id, task_id, target_version, direction_sha256, input_fingerprint);

CREATE INDEX IF NOT EXISTS research_closeout_deliveries_scope_id_idx
    ON research_closeout_deliveries
    (project_id, task_id, delivery_id);

DROP INDEX IF EXISTS research_closeout_deliveries_member_idx;

CREATE INDEX IF NOT EXISTS research_closeout_deliveries_member_id_idx
    ON research_closeout_deliveries
    (project_id, task_id, member_id, delivery_id);

ALTER TABLE research_closeout_deliveries
    DROP CONSTRAINT IF EXISTS rcd_project_id_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_task_id_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_direction_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_direction_sha256_hex,
    DROP CONSTRAINT IF EXISTS rcd_input_fingerprint_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_attempt_purpose_valid,
    DROP CONSTRAINT IF EXISTS rcd_member_id_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_instance_id_nonempty,
    DROP CONSTRAINT IF EXISTS rcd_event_ids_array,
    DROP CONSTRAINT IF EXISTS rcd_review_version_nonneg,
    DROP CONSTRAINT IF EXISTS rcd_supersedes_not_self,
    DROP CONSTRAINT IF EXISTS rcd_created_at_finite,
    DROP CONSTRAINT IF EXISTS rcd_updated_at_finite;

ALTER TABLE research_closeout_deliveries
    ADD CONSTRAINT rcd_project_id_nonempty CHECK (length(btrim(project_id)) > 0),
    ADD CONSTRAINT rcd_task_id_nonempty CHECK (length(btrim(task_id)) > 0),
    ADD CONSTRAINT rcd_direction_nonempty CHECK (length(btrim(direction)) > 0),
    ADD CONSTRAINT rcd_direction_sha256_hex CHECK (direction_sha256 ~ '^[0-9a-f]{64}$'),
    ADD CONSTRAINT rcd_input_fingerprint_nonempty CHECK (length(btrim(input_fingerprint)) > 0),
    ADD CONSTRAINT rcd_attempt_purpose_valid CHECK (
        attempt_purpose IN (
            'new',
            'repair',
            'new_evidence',
            'new_version',
            'independent_reproduce',
            'handover_recovery',
            'recovered_handoff'
        )
    ) NOT VALID,
    ADD CONSTRAINT rcd_member_id_nonempty CHECK (length(btrim(member_id)) > 0),
    ADD CONSTRAINT rcd_instance_id_nonempty CHECK (length(btrim(instance_id)) > 0),
    ADD CONSTRAINT rcd_event_ids_array CHECK (jsonb_typeof(event_ids) = 'array'),
    ADD CONSTRAINT rcd_review_version_nonneg CHECK (review_version >= 0),
    ADD CONSTRAINT rcd_supersedes_not_self CHECK (
        supersedes_delivery_id IS NULL OR supersedes_delivery_id <> delivery_id
    ),
    ADD CONSTRAINT rcd_created_at_finite CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    ),
    ADD CONSTRAINT rcd_updated_at_finite CHECK (
        updated_at >= 0 AND updated_at < 'Infinity'::double precision
    );

ALTER TABLE research_closeout_delivery_events
    DROP CONSTRAINT IF EXISTS research_closeout_delivery_events_delivery_id_fkey,
    DROP CONSTRAINT IF EXISTS rcde_actor_member_nonempty,
    DROP CONSTRAINT IF EXISTS rcde_actor_role_nonempty,
    DROP CONSTRAINT IF EXISTS rcde_created_at_finite;

ALTER TABLE research_closeout_delivery_events
    ADD CONSTRAINT research_closeout_delivery_events_delivery_id_fkey
        FOREIGN KEY (delivery_id) REFERENCES research_closeout_deliveries(delivery_id)
        ON DELETE RESTRICT,
    ADD CONSTRAINT rcde_actor_member_nonempty CHECK (length(btrim(actor_member)) > 0),
    ADD CONSTRAINT rcde_actor_role_nonempty CHECK (length(btrim(actor_role)) > 0),
    ADD CONSTRAINT rcde_created_at_finite CHECK (
        created_at >= 0 AND created_at < 'Infinity'::double precision
    );

CREATE OR REPLACE FUNCTION research_closeout_delivery_events_append_only()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF TG_OP = 'UPDATE' OR TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'research_closeout_delivery_events is append-only; UPDATE and DELETE are not allowed';
    END IF;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION research_closeout_delivery_events_no_truncate()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'research_closeout_delivery_events is append-only; TRUNCATE is not allowed';
END $$;

DROP TRIGGER IF EXISTS research_closeout_delivery_events_append_only_trigger
    ON research_closeout_delivery_events;
CREATE TRIGGER research_closeout_delivery_events_append_only_trigger
    BEFORE UPDATE OR DELETE ON research_closeout_delivery_events
    FOR EACH ROW EXECUTE FUNCTION research_closeout_delivery_events_append_only();

DROP TRIGGER IF EXISTS research_closeout_delivery_events_no_truncate_trigger
    ON research_closeout_delivery_events;
CREATE TRIGGER research_closeout_delivery_events_no_truncate_trigger
    BEFORE TRUNCATE ON research_closeout_delivery_events
    FOR EACH STATEMENT EXECUTE FUNCTION research_closeout_delivery_events_no_truncate();
