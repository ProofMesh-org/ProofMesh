-- Only for the exact pre-sync dev ledger (#1215). The caller pins the schema,
-- verifies the entire prefix and owns the advisory lock and transaction.
-- Fail on collisions. Keep the original ledger, rows, ownership, indexes and
-- ACLs in place before 0036..0038 retire the old names. No table data copies.
CREATE TABLE pm_dev33_schema_migrations AS TABLE schema_migrations;
ALTER TABLE node_summary_changes RENAME TO pm_dev33_node_summary_changes;
ALTER TABLE failure_evidence RENAME TO pm_dev33_failure_evidence;
ALTER TABLE proposal_attempts RENAME TO pm_dev33_proposal_attempts;
ALTER TABLE submission_attempts RENAME TO pm_dev33_submission_attempts;
ALTER TABLE node_event_outbox RENAME TO pm_dev33_node_event_outbox;
ALTER TABLE exploration_events RENAME TO pm_dev33_exploration_events;
ALTER TABLE exploration_grants RENAME TO pm_dev33_exploration_grants;
ALTER TABLE exploration_decisions RENAME TO pm_dev33_exploration_decisions;
ALTER TABLE explorations RENAME TO pm_dev33_explorations;
ALTER TABLE exploration_settings RENAME TO pm_dev33_exploration_settings;

-- Detached history must neither block deletes on active tables nor lose rows
-- on cascade. Leave foreign keys within the archived group intact.
ALTER TABLE pm_dev33_node_summary_changes DROP CONSTRAINT node_summary_changes_node_id_fkey;
ALTER TABLE pm_dev33_submission_attempts DROP CONSTRAINT submission_attempts_node_id_fkey;
ALTER TABLE pm_dev33_exploration_decisions
    DROP CONSTRAINT exploration_decisions_task_id_fkey,
    DROP CONSTRAINT exploration_decisions_node_id_fkey;
ALTER TABLE pm_dev33_explorations DROP CONSTRAINT explorations_node_id_fkey;
ALTER TABLE pm_dev33_exploration_settings DROP CONSTRAINT exploration_settings_task_id_fkey;
