
CREATE OR REPLACE FUNCTION pm_trg_release_worker_slot() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    UPDATE verifier_workers SET active_jobs = GREATEST(0, active_jobs - 1)
        WHERE worker_id = OLD.worker_id;
    RETURN COALESCE(NEW, OLD);
END;
$$;
CREATE OR REPLACE TRIGGER release_certificate_slot
    AFTER UPDATE OF status ON certificate_jobs
    FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
    EXECUTE FUNCTION pm_trg_release_worker_slot();

CREATE OR REPLACE TRIGGER remove_certificate_slot
    AFTER DELETE ON certificate_jobs
    FOR EACH ROW WHEN (OLD.status = 'CLAIMED')
    EXECUTE FUNCTION pm_trg_release_worker_slot();

CREATE OR REPLACE TRIGGER release_verifier_slot
    AFTER UPDATE OF status ON verification_jobs
    FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
    EXECUTE FUNCTION pm_trg_release_worker_slot();

CREATE OR REPLACE TRIGGER release_build_slot
    AFTER UPDATE OF status ON module_build_jobs
    FOR EACH ROW WHEN (OLD.status = 'CLAIMED' AND NEW.status != 'CLAIMED')
    EXECUTE FUNCTION pm_trg_release_worker_slot();
