CREATE TABLE IF NOT EXISTS node_event_outbox (
    cursor_id BIGSERIAL PRIMARY KEY,
    producer_key UUID NOT NULL DEFAULT gen_random_uuid() UNIQUE,
    job_hash TEXT NOT NULL,
    job_seq BIGINT NOT NULL CHECK (job_seq > 0),
    task_hash TEXT NOT NULL,
    worker_hash TEXT,
    claim_hash TEXT,
    lease_epoch INTEGER NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('QUEUED','CLAIMED')),
    source_ms BIGINT NOT NULL,
    available_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    generation BIGINT NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    isolated_reason TEXT,
    archived_at TIMESTAMPTZ,
    UNIQUE(job_hash, job_seq)
);
CREATE INDEX IF NOT EXISTS node_event_ready ON node_event_outbox(available_at, cursor_id)
    WHERE archived_at IS NULL AND isolated_reason IS NULL;
CREATE INDEX IF NOT EXISTS node_event_pending ON node_event_outbox(job_hash, job_seq)
    WHERE archived_at IS NULL;

CREATE OR REPLACE FUNCTION capture_verification_event() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    business_key TEXT := encode(sha256(convert_to(NEW.job_id,'UTF8')),'hex');
BEGIN
    IF NEW.task_id IS NULL OR btrim(NEW.task_id) = '' OR NEW.status NOT IN ('QUEUED','CLAIMED') THEN
        RETURN NEW;
    END IF;
    IF TG_OP = 'UPDATE' AND NEW.status = OLD.status AND NEW.lease_epoch = OLD.lease_epoch THEN
        RETURN NEW;
    END IF;
    -- Updates to one job are serialized by the verification_jobs row lock.
    EXECUTE format('INSERT INTO %1$I.node_event_outbox(job_hash,job_seq,task_hash,worker_hash,claim_hash,lease_epoch,state,source_ms)
        VALUES ($1, COALESCE((SELECT max(job_seq) FROM %1$I.node_event_outbox WHERE job_hash=$1),0)+1,
                $2,$3,$4,$5,$6,floor(extract(epoch FROM clock_timestamp())*1000)::bigint)',TG_TABLE_SCHEMA)
    USING business_key,encode(sha256(convert_to(NEW.task_id,'UTF8')),'hex'),
        encode(sha256(convert_to(NULLIF(NEW.worker_id,''),'UTF8')),'hex'),
        encode(sha256(convert_to(NULLIF(NEW.claim_id,''),'UTF8')),'hex'),NEW.lease_epoch,NEW.status;
    RETURN NEW;
END $$;

DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid='verification_jobs'::regclass AND tgname='capture_verification_event') THEN
        CREATE TRIGGER capture_verification_event AFTER INSERT OR UPDATE OF status,lease_epoch ON verification_jobs
            FOR EACH ROW EXECUTE FUNCTION capture_verification_event();
        ALTER TABLE verification_jobs DISABLE TRIGGER capture_verification_event;
    END IF;
END $$;
