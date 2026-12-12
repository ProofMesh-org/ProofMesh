-- Both new sources are opt-in. Do not change an existing queue capture setting.
ALTER TABLE node_event_outbox DROP CONSTRAINT IF EXISTS node_event_outbox_state_check;
ALTER TABLE node_event_outbox ADD CONSTRAINT node_event_outbox_state_check
    CHECK (state IN ('QUEUED','CLAIMED','DONE','FAILED','EXPIRED','VERIFIED','REJECTED','INCONCLUSIVE'));

CREATE OR REPLACE FUNCTION capture_terminal_job() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    business_key TEXT := encode(sha256(convert_to(NEW.job_id,'UTF8')),'hex');
    worker TEXT := NEW.worker_id;
    claim TEXT := NEW.claim_id;
BEGIN
    IF NEW.task_id IS NULL OR btrim(NEW.task_id)='' OR NEW.status NOT IN ('DONE','FAILED','EXPIRED') THEN
        RETURN NEW;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        IF NEW.status=OLD.status AND NEW.lease_epoch=OLD.lease_epoch THEN RETURN NEW; END IF;
        IF NEW.lease_epoch=OLD.lease_epoch THEN
            worker := COALESCE(worker,OLD.worker_id);
            claim := COALESCE(claim,OLD.claim_id);
        END IF;
    END IF;
    EXECUTE format('INSERT INTO %1$I.node_event_outbox(job_hash,job_seq,task_hash,worker_hash,claim_hash,lease_epoch,state,source_ms)
        VALUES ($1,COALESCE((SELECT max(job_seq) FROM %1$I.node_event_outbox WHERE job_hash=$1),0)+1,
            $2,$3,$4,$5,$6,floor(extract(epoch FROM clock_timestamp())*1000)::bigint)',TG_TABLE_SCHEMA)
    USING business_key,encode(sha256(convert_to(NEW.task_id,'UTF8')),'hex'),
        encode(sha256(convert_to(NULLIF(worker,''),'UTF8')),'hex'),
        encode(sha256(convert_to(NULLIF(claim,''),'UTF8')),'hex'),NEW.lease_epoch,NEW.status;
    RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION capture_verification_result() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    business_key TEXT := 'node:' || encode(sha256(convert_to(NEW.node_id,'UTF8')),'hex');
    task TEXT;
    verdict TEXT;
BEGIN
    -- Verification rows reference a node, not a queue job. Serialize only that node.
    EXECUTE format('SELECT task_id FROM %I.nodes WHERE node_id=$1 FOR NO KEY UPDATE',TG_TABLE_SCHEMA)
        INTO STRICT task USING NEW.node_id;
    verdict := CASE
        WHEN NEW.counts_toward_job_outcome<>1 THEN 'INCONCLUSIVE'
        WHEN NEW.ok=0 OR NEW.guard_ok=0 THEN 'REJECTED'
        WHEN NEW.ok=1 AND NEW.guard_ok=1 AND NEW.compiler_checked=1 AND NEW.backend IN ('lean','docker') THEN 'VERIFIED'
        ELSE 'INCONCLUSIVE' END;
    EXECUTE format('INSERT INTO %1$I.node_event_outbox(job_hash,job_seq,task_hash,lease_epoch,state,source_ms)
        VALUES ($1,COALESCE((SELECT max(job_seq) FROM %1$I.node_event_outbox WHERE job_hash=$1),0)+1,
            $2,$3,$4,floor(extract(epoch FROM clock_timestamp())*1000)::bigint)',TG_TABLE_SCHEMA)
    USING business_key,encode(sha256(convert_to(task,'UTF8')),'hex'),NEW.lease_epoch,verdict;
    RETURN NEW;
END $$;

DO $$ BEGIN
    IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid='verification_jobs'::regclass AND tgname='capture_terminal_job') THEN
        CREATE TRIGGER capture_terminal_job AFTER INSERT OR UPDATE OF status,lease_epoch ON verification_jobs
            FOR EACH ROW EXECUTE FUNCTION capture_terminal_job();
        ALTER TABLE verification_jobs DISABLE TRIGGER capture_terminal_job;
    END IF;
    IF NOT EXISTS (SELECT FROM pg_trigger WHERE tgrelid='verifications'::regclass AND tgname='capture_verification_result') THEN
        CREATE TRIGGER capture_verification_result AFTER INSERT ON verifications
            FOR EACH ROW EXECUTE FUNCTION capture_verification_result();
        ALTER TABLE verifications DISABLE TRIGGER capture_verification_result;
    END IF;
END $$;
