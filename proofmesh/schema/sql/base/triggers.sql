
CREATE OR REPLACE FUNCTION pm_trg_summary_on_node_insert() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO node_summary_changes(node_id, task_id) VALUES(NEW.node_id, NEW.task_id);
    RETURN NEW;
END;
$$;
CREATE OR REPLACE TRIGGER summary_on_insert
    AFTER INSERT ON nodes
    FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_node_insert();

CREATE OR REPLACE FUNCTION pm_trg_summary_on_node_update() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO node_summary_changes(node_id, task_id) VALUES(NEW.node_id, NEW.task_id)
        ON CONFLICT (node_id) DO UPDATE SET task_id = EXCLUDED.task_id, change_id = DEFAULT;
    RETURN NEW;
END;
$$;
CREATE OR REPLACE TRIGGER summary_on_update
    AFTER UPDATE OF status, version, planner_guidance, dispatch_paused, pause_reason,
                    pause_category, draft_checkpoint, difficulty, min_tier, preferred_tier, depends_on
    ON nodes
    FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_node_update();

CREATE OR REPLACE FUNCTION pm_trg_summary_on_failure() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO node_summary_changes(node_id, task_id)
        SELECT node_id, task_id FROM nodes WHERE node_id = NEW.node_id
        ON CONFLICT (node_id) DO UPDATE SET task_id = EXCLUDED.task_id, change_id = DEFAULT;
    RETURN NEW;
END;
$$;
CREATE OR REPLACE TRIGGER summary_on_failure
    AFTER INSERT ON negative_cache
    FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_failure();

CREATE OR REPLACE TRIGGER summary_on_failure_update
    AFTER UPDATE ON negative_cache
    FOR EACH ROW EXECUTE FUNCTION pm_trg_summary_on_failure();

CREATE OR REPLACE FUNCTION pm_trg_clear_participant_budget() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    NEW.initial_activity_deadline_at := NULL;
    NEW.session_deadline_at := NULL;
    NEW.max_verify_attempts := NULL;
    NEW.token_budget := NULL;
    NEW.verify_attempts_used := 0;
    RETURN NEW;
END;
$$;
CREATE OR REPLACE TRIGGER clear_participant_budget
    BEFORE UPDATE OF status ON nodes
    FOR EACH ROW
    WHEN (NEW.status != 'LEASED'
          AND (NEW.initial_activity_deadline_at IS NOT NULL OR NEW.session_deadline_at IS NOT NULL
               OR NEW.max_verify_attempts IS NOT NULL
               OR NEW.token_budget IS NOT NULL OR NEW.verify_attempts_used != 0))
    EXECUTE FUNCTION pm_trg_clear_participant_budget();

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
