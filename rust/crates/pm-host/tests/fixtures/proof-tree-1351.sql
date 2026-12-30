-- Seed only a newly migrated, disposable local PostgreSQL database.
-- Synthetic labels and placeholder text only. No worker or proof submission.
BEGIN;
DO $$
BEGIN
  IF EXISTS (SELECT FROM tasks) THEN
    RAISE EXCEPTION 'expected a fresh test database';
  END IF;
END $$;

INSERT INTO tasks (task_id, module_name, frozen_statement, imports, backend, owner_planner,
                   merged_source, shared_prelude)
VALUES ('T-1351', 'Synthetic.Tree', 'Synthetic root', '[]', 'lean', 'Plan',
        repeat('SYNTHETIC-MERGED-ONLY ', 24000), 'SYNTHETIC-CONTEXT-ONLY');

INSERT INTO nodes (node_id, task_id, statement, imports, status)
VALUES ('root', 'T-1351', 'Synthetic root', '[]', 'DECOMPOSED');

-- 140 branches, including two with at least three pages of children.
INSERT INTO nodes (node_id, task_id, parent_node_id, statement, imports, status)
SELECT 'b' || lpad(i::text, 3, '0'), 'T-1351', 'root', 'Synthetic branch ' || i, '[]', 'DECOMPOSED'
FROM generate_series(1, 140) i ORDER BY i;

-- One leaf has a primary path longer than two 50-node segments.
INSERT INTO nodes (node_id, task_id, parent_node_id, statement, imports, status)
SELECT 'd' || i, 'T-1351', CASE WHEN i = 1 THEN 'b140' ELSE 'd' || (i - 1) END,
       'Synthetic depth ' || i, '[]', 'DECOMPOSED'
FROM generate_series(1, 120) i ORDER BY i;

INSERT INTO nodes (node_id, task_id, parent_node_id, statement, imports, status,
                   depends_on, dispatch_paused, verified_body)
SELECT 'leaf' || lpad(i::text, 4, '0'), 'T-1351',
       CASE WHEN i = 8462 THEN 'd120' ELSE
         'b' || lpad((CASE WHEN i <= 130 THEN 1 WHEN i <= 260 THEN 2
                          ELSE 3 + ((i - 261) % 138) END)::text, 3, '0') END,
       'Synthetic lemma ' || i || ' on independent finite sets with equal cardinality. '
           || 'Placeholder statement, fixture ' || md5(i::text)
           || CASE WHEN i = 8462 THEN ' DeepNeedle1351' ELSE '' END,
       '[]', CASE WHEN i <= 8306 THEN 'VERIFIED' WHEN i = 8460 THEN 'NEEDS_REPLAN' ELSE 'OPEN' END,
       CASE WHEN i = 8462 THEN '["leaf0001"]' ELSE '[]' END,
       CASE WHEN i = 8459 THEN 1 ELSE 0 END,
       CASE WHEN i <= 8306 THEN 'SYNTHETIC-DETAIL-ONLY' END
FROM generate_series(1, 8462) i ORDER BY i;

INSERT INTO nodes (node_id, task_id, parent_node_id, statement, imports, status)
VALUES ('retired', 'T-1351', 'root', 'PRUNED-ONLY', '[]', 'PRUNED');
INSERT INTO node_edges (task_id, parent_id, child_id) VALUES ('T-1351', 'b002', 'leaf8461');
INSERT INTO negative_cache (node_id, version, failure_class, strategy_fingerprint, tried_approach,
                            lean_error_digest, verifiable_fact, recommended_action, model_family,
                            compiler_fact, compiler_digest)
VALUES ('leaf8462', 1, 'other', 'fixture', '', '', '', '', 'fixture', '', '');
COMMIT;
ANALYZE tasks, nodes, node_edges, negative_cache;
