-- Bounded dispatch-guard lease TTL, release audit fields, and expiry-aware
-- trigger predicates so wedged guards expire or can be admin force-released.
ALTER TABLE pm_project_dispatch_guards
    ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS release_reason TEXT,
    ADD COLUMN IF NOT EXISTS release_note TEXT;

ALTER TABLE pm_project_dispatch_guard_tombstones
    ADD COLUMN IF NOT EXISTS release_note TEXT;

-- Backfill existing wedged active guards to acquired_at + 30 minutes (so stale
-- rows unblock immediately) and inactive historical guards to 'released', BEFORE
-- installing the default for future rows.
UPDATE pm_project_dispatch_guards
SET expires_at = acquired_at + interval '30 minutes'
WHERE expires_at IS NULL AND active;

UPDATE pm_project_dispatch_guards
SET release_reason = 'released'
WHERE NOT active AND release_reason IS NULL;

ALTER TABLE pm_project_dispatch_guards
    ALTER COLUMN expires_at SET DEFAULT (clock_timestamp() + interval '30 minutes');

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conrelid = 'pm_project_dispatch_guards'::regclass
          AND conname = 'pm_project_dispatch_guards_expiry_after_acquire'
    ) THEN
        ALTER TABLE pm_project_dispatch_guards
            ADD CONSTRAINT pm_project_dispatch_guards_expiry_after_acquire
            CHECK (expires_at IS NULL OR expires_at > acquired_at);
    END IF;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conrelid = 'pm_project_dispatch_guards'::regclass
          AND conname = 'pm_project_dispatch_guards_release_reason_check'
    ) THEN
        ALTER TABLE pm_project_dispatch_guards
            ADD CONSTRAINT pm_project_dispatch_guards_release_reason_check
            CHECK (
                (active AND release_reason IS NULL)
                OR (NOT active AND release_reason IN ('released', 'expired', 'admin_force_released'))
            );
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS pm_project_dispatch_guards_active_expiry
    ON pm_project_dispatch_guards (expires_at)
    WHERE active AND expires_at IS NOT NULL;

-- Serialize every generation-changing write through the work row, keeping the
-- pinned tuple immutable only while a non-expired guard remains active.
CREATE OR REPLACE FUNCTION pm_reject_guarded_work_change() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE p TEXT; w TEXT; bench TEXT; d_old TEXT; d_new TEXT; busy BOOLEAN;
BEGIN
    IF TG_TABLE_NAME = 'pm_work_items' THEN
        p := COALESCE(OLD.project_id, NEW.project_id);
        w := COALESCE(OLD.work_id, NEW.work_id);
    ELSIF TG_TABLE_NAME = 'pm_project_benches' THEN
        p := COALESCE(OLD.project_id, NEW.project_id);
        bench := COALESCE(OLD.bench_id, NEW.bench_id);
        PERFORM 1 FROM pm_work_items WHERE project_id=p AND bench_id=bench ORDER BY work_id FOR UPDATE;
        SELECT EXISTS(
            SELECT 1 FROM pm_project_dispatch_guards
            WHERE project_id=p AND bench_id=bench AND active
              AND (expires_at IS NULL OR expires_at > clock_timestamp())
        ) INTO busy;
        IF busy THEN RAISE EXCEPTION 'dispatch_guard_active' USING ERRCODE='55000'; END IF;
        IF TG_OP='DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
    ELSIF TG_TABLE_NAME = 'pm_delivery_verifications' THEN
        p := OLD.project_id;
        w := OLD.work_id;
        d_old := OLD.delivery_id;
        IF TG_OP = 'UPDATE' THEN
            d_new := NEW.delivery_id;
        END IF;
        PERFORM 1 FROM pm_work_items WHERE project_id=p AND work_id=w FOR UPDATE;
        SELECT EXISTS(
            SELECT 1 FROM pm_project_dispatch_guards
            WHERE project_id=p AND work_id=w AND active
              AND (expires_at IS NULL OR expires_at > clock_timestamp())
              AND (delivery_id=d_old OR (d_new IS NOT NULL AND delivery_id=d_new))
        ) INTO busy;
        IF busy THEN RAISE EXCEPTION 'dispatch_guard_active' USING ERRCODE='55000'; END IF;
        IF TG_OP='DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
    ELSIF TG_TABLE_NAME = 'pm_deliveries' THEN
        p := COALESCE(OLD.project_id, NEW.project_id);
        w := COALESCE(OLD.work_id, NEW.work_id);
    ELSE
        p := COALESCE(OLD.project_id, NEW.project_id);
        w := COALESCE(OLD.work_id, NEW.work_id);
    END IF;
    PERFORM 1 FROM pm_work_items WHERE project_id=p AND work_id=w FOR UPDATE;
    SELECT EXISTS(
        SELECT 1 FROM pm_project_dispatch_guards
        WHERE project_id=p AND work_id=w AND active
          AND (expires_at IS NULL OR expires_at > clock_timestamp())
    ) INTO busy;
    IF busy THEN RAISE EXCEPTION 'dispatch_guard_active' USING ERRCODE='55000'; END IF;
    IF TG_OP='DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;
