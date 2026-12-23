-- Durable Host-side send reservations for current accepted project deliveries.
CREATE TABLE IF NOT EXISTS pm_project_dispatch_guards (
    guard_id UUID PRIMARY KEY,
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    work_version BIGINT NOT NULL,
    lease_epoch BIGINT NOT NULL,
    manifest_version TEXT NOT NULL,
    bench_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    content_sha256 TEXT NOT NULL CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
    active BOOLEAN NOT NULL,
    acquired_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    released_at TIMESTAMPTZ,
    FOREIGN KEY (project_id, work_id) REFERENCES pm_work_items(project_id, work_id),
    FOREIGN KEY (project_id, delivery_id) REFERENCES pm_deliveries(project_id, delivery_id),
    CHECK ((active AND released_at IS NULL) OR (NOT active AND released_at IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS pm_project_dispatch_guards_active_bench
    ON pm_project_dispatch_guards(project_id, bench_id) WHERE active;
CREATE UNIQUE INDEX IF NOT EXISTS pm_project_dispatch_guards_one_active_work
    ON pm_project_dispatch_guards(project_id, work_id) WHERE active;

CREATE TABLE IF NOT EXISTS pm_project_dispatch_guard_tombstones (
    guard_id UUID PRIMARY KEY,
    project_id TEXT NOT NULL,
    work_id TEXT NOT NULL,
    released_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

-- Serialize every generation-changing write through the work row, then keep
-- the pinned tuple immutable while any guard remains active.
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
        SELECT EXISTS(SELECT 1 FROM pm_project_dispatch_guards
                      WHERE project_id=p AND bench_id=bench AND active) INTO busy;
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
    SELECT EXISTS(SELECT 1 FROM pm_project_dispatch_guards
                  WHERE project_id=p AND work_id=w AND active) INTO busy;
    IF busy THEN RAISE EXCEPTION 'dispatch_guard_active' USING ERRCODE='55000'; END IF;
    IF TG_OP='DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
END $$;

DROP TRIGGER IF EXISTS pm_work_dispatch_guard ON pm_work_items;
CREATE TRIGGER pm_work_dispatch_guard BEFORE UPDATE OR DELETE ON pm_work_items
    FOR EACH ROW EXECUTE FUNCTION pm_reject_guarded_work_change();
DROP TRIGGER IF EXISTS pm_bench_dispatch_guard ON pm_project_benches;
CREATE TRIGGER pm_bench_dispatch_guard BEFORE UPDATE OR DELETE ON pm_project_benches
    FOR EACH ROW EXECUTE FUNCTION pm_reject_guarded_work_change();
DROP TRIGGER IF EXISTS pm_delivery_dispatch_guard ON pm_deliveries;
CREATE TRIGGER pm_delivery_dispatch_guard BEFORE UPDATE OR DELETE ON pm_deliveries
    FOR EACH ROW EXECUTE FUNCTION pm_reject_guarded_work_change();
DROP TRIGGER IF EXISTS pm_delivery_verification_dispatch_guard ON pm_delivery_verifications;
CREATE TRIGGER pm_delivery_verification_dispatch_guard
    BEFORE UPDATE OR DELETE ON pm_delivery_verifications
    FOR EACH ROW EXECUTE FUNCTION pm_reject_guarded_work_change();
