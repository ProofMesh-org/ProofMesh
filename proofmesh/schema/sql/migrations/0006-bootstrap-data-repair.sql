
        INSERT INTO verifier_worker_owners(worker_id,member_id)
            SELECT worker_id,member_id FROM verifier_workers ON CONFLICT DO NOTHING;
        UPDATE replan_proposals SET status='SUPERSEDED'
            WHERE status='PENDING' AND EXISTS (
                SELECT 1 FROM nodes n WHERE n.node_id=replan_proposals.target_node_id
                AND (n.status='PRUNED' OR n.version!=replan_proposals.target_version)
            );
        INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,
            agent_id,member_key,model_id,model_family,harness,harness_version,started_at,last_activity_at)
        SELECT n.task_id,n.node_id,n.version,n.lease_epoch,n.claimed_by,
            btrim(split_part(n.claimed_by, ':', 1)),COALESCE(n.model_id,'unknown'),
            COALESCE(NULLIF(n.model_family,''),'unknown'),COALESCE(NULLIF(n.harness,''),'unknown'),
            COALESCE(NULLIF(n.harness_version,''),'unknown'),
            LEAST(EXTRACT(EPOCH FROM clock_timestamp()),n.lease_expires_at),
            LEAST(EXTRACT(EPOCH FROM clock_timestamp()),n.lease_expires_at)
        FROM nodes n
        WHERE n.status='LEASED' AND n.claimed_by IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM contribution_sessions s WHERE s.node_id=n.node_id
              AND s.lease_epoch=n.lease_epoch AND s.outcome='ACTIVE'
        );
    