"""Phase 0 contracts exercised against real PostgreSQL connections."""

from concurrent.futures import ThreadPoolExecutor
from time import monotonic, sleep

import psycopg
import pytest

from proofmesh.db import ProofMeshDB


# PostgreSQL catalog from the pre-split bootstrap. Each row lists a table and
# its indexes, including those created by primary key and unique constraints.
_BASELINE = """
certificate_jobs certificate_jobs_claimed_lease certificate_jobs_pkey certificate_jobs_queued_claim certificate_queue
contribution_sessions contrib_handoff contrib_node_epoch contrib_task_member contribution_sessions_pkey
dispatch_events dispatch_events_pkey
exploration_decisions exploration_decisions_pkey exploration_decisions_task_id_node_id_version_obstacle_key
exploration_events exploration_claim_attribution exploration_decision_events exploration_delivery exploration_events_pkey exploration_timeline
exploration_grants exploration_grants_pkey exploration_grants_work_id_epoch_key exploration_parent_credential
exploration_settings exploration_enabled exploration_settings_pkey
explorations exploration_member exploration_task explorations_pkey
failure_aggregates failure_aggregates_pkey failure_aggregates_task failure_aggregates_task_id_node_version_failure_class_prere_key
failure_evidence failure_evidence_pkey
github_audit github_audit_pkey
github_devices github_devices_github_id_name_role_key github_devices_pkey github_devices_token_hash_key
github_flows github_flows_pkey
github_legacy_usage github_legacy_usage_pkey
github_members github_members_member_id_key github_members_member_lower github_members_pkey
github_policy github_policy_pkey
github_requests github_requests_pkey github_requests_request_id_key
github_sessions github_sessions_pkey
global_notices global_notices_pkey global_notices_publisher_request_key_key global_schedule_ids
global_receipts global_receipts_pkey
host_maintenance host_maintenance_pkey
invite_codes invite_codes_code_hash_key invite_codes_pkey
member_presence member_presence_pkey
member_tokens member_tokens_member member_tokens_pkey member_tokens_token_hash_key
module_build_jobs module_build_jobs_claimed_lease module_build_jobs_pkey module_build_jobs_queued_claim module_build_queue
negative_cache cache_lookup negative_cache_pkey
node_edges node_edges_reverse node_edges_task_id_parent_id_child_id_key
node_summary_changes node_summary_changes_node_id_key node_summary_changes_pkey summary_changes_by_task
nodes nodes_pkey task_nodes
proofmesh_metrics proofmesh_metrics_pkey
proposal_attempts proposal_attempts_time
prover_instances prover_instances_agent_id_key prover_instances_pkey prover_instances_session_hash_key
public_verification_jobs public_verification_jobs_operation_member_id_agent_id_node__key public_verification_jobs_pending public_verification_jobs_pkey
replan_proposals replan_proposals_pkey replan_proposals_task
runtime_settings runtime_settings_pkey
schema_migrations schema_migrations_pkey
submission_attempts submission_attempts_node submission_attempts_pkey
submission_receipts submission_receipts_pkey
task_notes task_notes_author_time task_notes_pkey task_notes_task
tasks tasks_pkey
verification_attempts verification_attempt_member_completion verification_attempt_worker_completion verification_attempts_pkey
verification_jobs verification_jobs_pkey vjobs_capacity_request vjobs_claim vjobs_claim_id vjobs_class vjobs_lease vjobs_prover_lease vjobs_queued_claim vjobs_queued_expires vjobs_status_backend vjobs_submission
verification_result_cache verification_result_cache_lru verification_result_cache_pkey
verifications verifications_pkey
verifier_admission_challenges verifier_admission_challenge_expiry verifier_admission_challenges_pkey
verifier_admissions verifier_admissions_pkey
verifier_consistency verifier_consistency_pkey
verifier_health_events verifier_health_events_pkey
verifier_host verifier_host_pkey
verifier_inventory_parts verifier_inventory_expiry verifier_inventory_parts_pkey
verifier_legacy_handoffs verifier_legacy_handoffs_pkey
verifier_member_circuits verifier_member_circuits_pkey
verifier_member_cooldowns verifier_member_cooldowns_pkey
verifier_modules verifier_modules_pkey
verifier_worker_instances verifier_worker_instances_pkey verifier_worker_instances_worker_id_instance_id_key
verifier_worker_owners verifier_worker_owners_pkey
verifier_workers verifier_workers_member verifier_workers_pkey
"""


@pytest.fixture
def db():
    return ProofMeshDB()


def _pid(conn):
    return conn.execute("SELECT pg_backend_pid()").fetchone()[0]


def _advisory_locks(conn):
    return conn.execute("""
        SELECT classid, objid, objsubid FROM pg_locks
        WHERE locktype = 'advisory' AND pid = pg_backend_pid() AND granted
    """).fetchall()


def _wait_for_advisory_block(conn, holder_pid, future):
    deadline = monotonic() + 5
    while monotonic() < deadline:
        blocked = conn.execute("""
            SELECT 1 FROM pg_locks
            WHERE locktype = 'advisory' AND NOT granted
                AND %s = ANY(pg_blocking_pids(pid))
        """, (holder_pid,)).fetchone()
        if blocked:
            return
        if future.done():
            future.result()
            break
        sleep(0.01)
    pytest.fail("the second PostgreSQL session did not wait for the advisory lock")


def _insert_member(conn, member):
    conn.execute(
        "INSERT INTO member_presence(member_key, role, last_seen_at) VALUES (%s, 'prover', 0)",
        (member,),
    )


def _write_member(db, tx_options, expected_locks):
    with db.transaction(**tx_options) as conn:
        assert len(_advisory_locks(conn)) == expected_locks
        _insert_member(conn, "second")
        return _pid(conn)


@pytest.mark.parametrize(("holder_options", "waiter_options"), [
    pytest.param({"write": True}, {"lock": "schema"}, id="default-vs-schema"),
    pytest.param({"lock": "task", "lock_key": "task-a"},
                 {"lock": "task", "lock_key": "task-a"}, id="same-task"),
])
def test_advisory_lock_serializes_writes(db, holder_options, waiter_options):
    with ThreadPoolExecutor(max_workers=1) as executor:
        with db.transaction(**holder_options) as conn:
            holder_pid = _pid(conn)
            assert len(_advisory_locks(conn)) == 1
            _insert_member(conn, "first")
            future = executor.submit(_write_member, db, waiter_options, 1)
            _wait_for_advisory_block(conn, holder_pid, future)
            assert not future.done()
        assert future.result(timeout=5) != holder_pid


@pytest.mark.parametrize(("holder_options", "writer_options", "expected_locks"), [
    pytest.param({"lock": "task", "lock_key": "task-a"},
                 {"lock": "task", "lock_key": "task-b"}, 1, id="different-tasks"),
    pytest.param({"lock": "schema"},
                 {"lock": "task", "lock_key": "task-a"}, 1, id="schema-vs-task"),
    pytest.param({"lock": "schema"}, {"lock": "none"}, 0, id="schema-vs-none"),
    pytest.param({"lock": "task", "lock_key": "task-a"},
                 {"lock": "none"}, 0, id="task-vs-none"),
])
def test_independent_locks_allow_two_writers(db, holder_options, writer_options, expected_locks):
    with ThreadPoolExecutor(max_workers=1) as executor:
        with db.transaction(**holder_options) as conn:
            _insert_member(conn, "first")
            future = executor.submit(_write_member, db, writer_options, expected_locks)
            assert future.result(timeout=5) != _pid(conn)
            assert conn.execute("SELECT count(*) FROM member_presence").fetchone()[0] == 2


def test_task_lock_is_scoped_to_schema(db):
    other_db = ProofMeshDB()
    with ThreadPoolExecutor(max_workers=1) as executor:
        with db.transaction(lock="task", lock_key="task-a") as conn:
            future = executor.submit(_write_member, other_db, {"lock": "task", "lock_key": "task-a"}, 1)
            assert future.result(timeout=5) != _pid(conn)


@pytest.mark.parametrize(("options", "error"), [
    ({"lock": "invalid"}, "invalid transaction lock"),
    ({"write": False, "lock": "invalid"}, "invalid transaction lock"),
    ({"lock": "task"}, "requires a non-empty lock_key"),
    ({"lock": "task", "lock_key": ""}, "requires a non-empty lock_key"),
    ({"lock": "task", "lock_key": 1}, "requires a non-empty lock_key"),
])
def test_invalid_lock_options(db, options, error):
    with pytest.raises(ValueError, match=error):
        with db.transaction(**options):
            pytest.fail("invalid options opened a transaction")


@pytest.mark.parametrize("lock", ["schema", "task", "none"])
def test_read_only_transactions_take_no_advisory_lock(db, lock):
    key = "task-a" if lock == "task" else None
    with pytest.raises(psycopg.errors.ReadOnlySqlTransaction):
        with db.transaction(write=False, lock=lock, lock_key=key) as conn:
            assert conn.execute("SHOW transaction_read_only").fetchone()[0] == "on"
            assert _advisory_locks(conn) == []
            with pytest.raises(PermissionError, match="cannot upgrade"):
                with db.transaction():
                    pytest.fail("a nested write opened in a read-only transaction")
            _insert_member(conn, "read-only")


@pytest.mark.parametrize(("options", "lock_count"), [
    ({"lock": "task", "lock_key": "task-a"}, 1),
    ({"lock": "none"}, 0),
])
def test_nested_default_transaction_inherits_outer_lock(db, options, lock_count):
    with db.transaction(**options) as outer:
        locks = _advisory_locks(outer)
        assert len(locks) == lock_count
        with db.transaction() as nested:
            assert nested is outer
            assert _advisory_locks(nested) == locks


def test_lock_timeout_rolls_back_before_connection_reuse(db):
    other_db = ProofMeshDB(db.dsn, schema=db.schema)
    with other_db.transaction(write=False) as conn:
        conn.execute("SET lock_timeout = '250ms'")

    with db.transaction():
        with pytest.raises(psycopg.errors.LockNotAvailable):
            with other_db.transaction():
                pytest.fail("acquired a lock held by another session")
        with other_db.transaction(lock="none") as conn:
            _insert_member(conn, "after-timeout")


def _catalog(db):
    with db.transaction(write=False) as conn:
        rows = conn.execute("""
            SELECT t.relname, array_agg(i.relname) FILTER (WHERE i.relname IS NOT NULL)
            FROM pg_class t
            JOIN pg_namespace n ON n.oid = t.relnamespace
            LEFT JOIN pg_index x ON x.indrelid = t.oid
            LEFT JOIN pg_class i ON i.oid = x.indexrelid
            WHERE n.nspname = current_schema() AND t.relkind = 'r'
            GROUP BY t.relname
        """)
        return {table: set(indexes or ()) for table, indexes in rows}


def test_bootstrap_preserves_catalog_and_is_idempotent(db):
    baseline_rows = (line.split() for line in _BASELINE.strip().splitlines())
    expected = {table: set(indexes) for table, *indexes in baseline_rows}
    assert _catalog(db) == expected

    with db.transaction() as conn:
        _insert_member(conn, "existing")
    reopened = ProofMeshDB(db.dsn, schema=db.schema)
    assert _catalog(reopened) == expected
    with reopened.transaction(write=False) as conn:
        assert conn.execute("SELECT member_key FROM member_presence").fetchall() == [("existing",)]
