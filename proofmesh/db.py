"""Durable PostgreSQL blackboard with transaction-scoped advisory locks."""

import json
import logging
import os
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from . import broadcasts, goldbach_policy, migrations
from .pg import (
    PG_HELPER_FUNCTIONS,
    PGConnection,
    PGConnectionPool,
    resolve_database_url,
    validate_schema_name,
)
from .schema import SCHEMA
# Re-exported for callers importing the status tuple from this module.
from .schema.collaboration import REPLAN_PROPOSAL_STATUSES
from .timeouts import configured_timeout
from .verifier_contract import VerifyResult, apply_execution_class
from .verifier_health import log_event, record_event


def canonical_member(agent_id: str) -> str:
    return agent_id.split(":", 1)[0].strip()


def _mark_job_submission(conn, job_id, state, error=""):
    """Update an in-flight submission for a particular worker job."""
    conn.execute("""UPDATE submission_attempts SET state=?,error=?,updated_at=?
        WHERE state IN ('QUEUED','RUNNING')
          AND (operation,member_id,agent_id,node_id,lease_epoch,submission_id,request_digest) =
            (SELECT submission_operation,submission_member_id,submission_agent_id,node_id,
                    submission_lease_epoch,submission_id,submission_request_digest
             FROM verification_jobs WHERE job_id=?)""", (state, error[:512], time.time(), job_id))


_GATEWAY_ORDER_SQL = """(EXISTS (SELECT 1 FROM exploration_events origin WHERE origin.work_id=w.work_id
    AND origin.kind='goldbach_issued') OR
    (w.planner_agent='goldbach-gateway:auto' AND w.delegated_by!='goldbach-gateway'))"""
_ORDER_TASK_AVAILABLE_SQL = f"""(t.status='ACTIVE' OR
    (t.status='GOLDBACH_STANDBY' AND NOT {_GATEWAY_ORDER_SQL}))"""


def _reclaim_expired_explorations(conn, now=None):
    """Persist cleanup for leases and targets that can no longer execute."""
    now = time.time() if now is None else now
    stale_target = """EXISTS (SELECT 1 FROM nodes n WHERE n.node_id=w.node_id
        AND (n.version!=w.version OR n.status IN ('VERIFIED','PRUNED')))"""
    unavailable_task = f"""NOT EXISTS (SELECT 1 FROM tasks t WHERE t.task_id=w.task_id
        AND {_ORDER_TASK_AVAILABLE_SQL})"""
    grant_expired = """w.operations!='[]' AND w.created_at+60*w.minutes<=:now"""
    lease_expired = """w.status='LEASED' AND COALESCE(w.expires_at,0)<=:now"""
    return conn.execute(f"""UPDATE explorations AS w SET status=CASE
        WHEN {stale_target} OR {unavailable_task} THEN 'SUPERSEDED'
        WHEN w.status IN ('OPEN','LEASED','BUDGET_EXHAUSTED') AND {grant_expired} THEN 'GRANT_EXPIRED'
        WHEN {lease_expired} THEN 'OPEN'
        ELSE w.status END
        WHERE w.status IN ('OPEN','LEASED','CANDIDATE','BUDGET_EXHAUSTED')
          AND ({stale_target} OR {unavailable_task} OR {grant_expired} OR {lease_expired})""",
        {"now": now}).rowcount


# A worker that loses this many leases in a row is paused briefly before claiming again.
LEASE_COOLDOWN_THRESHOLD = 2
LEASE_COOLDOWN_SECONDS = 60


FAILURE_CLASSES = (
    "STATEMENT_FALSE", "HYPOTHESIS_WEAK", "MISSING_HYPOTHESIS", "MISSING_MATHLIB_LEMMA",
    "TACTIC_TIMEOUT", "OOM_BLOWUP", "LOCAL_STUCK",
)

# These reports describe a missing upstream obligation rather than a failed proof route.
PREREQUISITE_FAILURE_CLASSES = (
    "MISSING_MATHLIB_LEMMA", "MISSING_HYPOTHESIS", "HYPOTHESIS_WEAK",
)

NOTE_KINDS = ("mathlib_tip", "proof_idea", "blocker", "question", "planner_broadcast")

TRIGGERS = """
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
"""


def token_count(value):
    return int(value)


def reconcile_submission_attempts(conn, now=None):
    """Reconcile legacy attempts that have no public job to resume them."""
    now = time.time() if now is None else now
    public_pending = """SELECT 1 FROM public_verification_jobs AS p
        WHERE (p.operation,p.member_id,p.agent_id,p.node_id,p.lease_epoch,p.submission_id,p.request_digest)
            = (sa.operation,sa.member_id,sa.agent_id,sa.node_id,sa.lease_epoch,sa.submission_id,sa.request_digest)
        AND p.status IN ('QUEUED','RUNNING')"""
    terminal = conn.execute(f"""SELECT sa.operation,sa.member_id,sa.agent_id,sa.node_id,sa.lease_epoch,
            sa.submission_id,j.status,j.result_json FROM submission_attempts AS sa
        JOIN verification_jobs AS j
          ON j.submission_operation=sa.operation AND j.submission_member_id=sa.member_id
         AND j.submission_agent_id=sa.agent_id AND j.node_id=sa.node_id
         AND j.submission_lease_epoch=sa.lease_epoch AND j.submission_id=sa.submission_id
         AND j.submission_request_digest=sa.request_digest
        WHERE sa.state IN ('QUEUED','RUNNING')
          AND NOT EXISTS ({public_pending})
          AND j.status IN ('DONE','FAILED','EXPIRED')
          AND j.seq=(SELECT MAX(j2.seq) FROM verification_jobs AS j2
                     WHERE j2.submission_operation=sa.operation AND j2.submission_member_id=sa.member_id
                       AND j2.submission_agent_id=sa.agent_id AND j2.node_id=sa.node_id
                       AND j2.submission_lease_epoch=sa.lease_epoch AND j2.submission_id=sa.submission_id
                       AND j2.submission_request_digest=sa.request_digest)""").fetchall()
    for row in terminal:
        result = {}
        try:
            result = json.loads(row["result_json"] or "{}")
        except (TypeError, ValueError, RecursionError):
            result = {}
        if not isinstance(result, dict):
            result = {}
        completed = row["status"] == "DONE" and result.get("ok") is True
        errors = result.get("errors") if isinstance(result.get("errors"), list) else []
        detail = result.get("suggested_action") or "; ".join(str(error) for error in errors) \
            or result.get("lean_error_digest") or f"remote verification {row['status'].lower()}"
        if completed:
            detail = "Host restarted before applying the verified result; retry the same submission"
        conn.execute("""UPDATE submission_attempts SET state='FAILED',error=%s,updated_at=%s
            WHERE operation=%s AND member_id=%s AND agent_id=%s AND node_id=%s AND lease_epoch=%s AND submission_id=%s""",
                     (str(detail)[:512], now,
                      row["operation"], row["member_id"], row["agent_id"], row["node_id"],
                      row["lease_epoch"], row["submission_id"]))
    interrupted = conn.execute(f"""UPDATE submission_attempts AS sa SET state='FAILED',
        error='Host restarted before remote verification completed',updated_at=%s
        WHERE state IN ('QUEUED','RUNNING') AND NOT EXISTS ({public_pending}) AND NOT EXISTS (
            SELECT 1 FROM verification_jobs AS j WHERE j.submission_operation=sa.operation
              AND j.submission_member_id=sa.member_id
              AND j.submission_agent_id=sa.agent_id
              AND j.node_id=sa.node_id
              AND j.submission_lease_epoch=sa.lease_epoch
              AND j.submission_id=sa.submission_id
              AND j.submission_request_digest=sa.request_digest
              AND j.status IN ('QUEUED','CLAIMED'))""", (now,)).rowcount
    return len(terminal) + interrupted


def touch_presence(conn, member_key, *, role, roles=None, harness=None, model_id=None, action="", now=None):
    if not member_key:
        return
    conn.execute("""INSERT INTO member_presence(member_key, role, roles, harness, model_id, last_seen_at, last_action)
        VALUES(%s,%s,%s,%s,%s,%s,%s) ON CONFLICT(member_key) DO UPDATE SET
        role=EXCLUDED.role, roles=EXCLUDED.roles, last_seen_at=EXCLUDED.last_seen_at, last_action=EXCLUDED.last_action,
        harness=COALESCE(NULLIF(EXCLUDED.harness,'unknown'),member_presence.harness),
        model_id=CASE WHEN EXCLUDED.last_action='report_presence' THEN EXCLUDED.model_id
                      ELSE COALESCE(NULLIF(EXCLUDED.model_id,'unknown'),member_presence.model_id) END""",
        (member_key, role, json.dumps(sorted(set(roles or ()) | {role})), harness or "unknown", model_id or "unknown",
         time.time() if now is None else now, action))


def start_session(conn, node, epoch, agent_id, model_id, model_family, harness, harness_version, now):
    conn.execute("""INSERT INTO contribution_sessions(task_id,node_id,node_version,lease_epoch,
        agent_id,member_key,model_id,model_family,harness,harness_version,started_at,last_activity_at)
        VALUES(%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s)""",
        (node["task_id"], node["node_id"], node["version"], epoch,
         agent_id, canonical_member(agent_id), model_id, model_family, harness, harness_version, now, now))


def expire_certificate_jobs(conn, now):
    return conn.execute("""UPDATE certificate_jobs SET status=CASE WHEN attempts>=3 THEN 'FAILED' ELSE 'QUEUED' END,
        diagnostic='certificate worker lease expired', worker_id=NULL, worker_admission=NULL, lease_expires_at=NULL
        WHERE status='CLAIMED' AND (lease_expires_at<=%s OR NOT EXISTS (
            SELECT 1 FROM verifier_admissions WHERE token_hash=certificate_jobs.worker_admission AND expires_at>%s
        ))""", (now, now)).rowcount


# Successful replica votes are independent of the budget for failed executions.
VERIFICATION_RETRY_BUDGET = "attempts - pm_json_array_length(replica_members) < max_attempts"
DEFERRED_VERIFICATION = "expires_at IS NULL AND result_json IS NOT NULL"


def env_fault_attempt_limit(max_attempts):
    """Keep the legacy retry budget, but bound repeated environment faults."""
    try:
        configured = int(os.getenv("PROOFMESH_MAX_ENV_FAULT_ATTEMPTS", "6"))
    except (TypeError, ValueError):
        configured = 6
    if configured < 1:
        configured = 6
    return max(configured, max_attempts)


def env_fault_attempt_count(conn, job_id):
    return conn.execute("""SELECT count(*) FROM verification_attempts
        WHERE job_id=%s AND execution_class='ENV_FAULT'""", (job_id,)).fetchone()[0]


def defer_verification(conn, job_id, result):
    """Keep the input and lease epoch for a worker with usable capacity."""
    conn.execute("""UPDATE verification_jobs SET status='QUEUED',worker_id=NULL,worker_member_id=NULL,
        worker_admission=NULL,claim_id=NULL,started_at=NULL,lease_expires_at=NULL,affinity_until=NULL,expires_at=NULL,
        execution_class='ENV_FAULT',result_json=%s WHERE job_id=%s""",
        (json.dumps(result.receipt()), job_id))
    _mark_job_submission(conn, job_id, "QUEUED")


def finish_verification_failure(conn, job_id, now, backend, reason, *, completion_digest=None):
    conn.execute("""UPDATE verification_attempts SET finished_at=%s,execution_class='TRANSPORT',
        retryable=1,counts_toward_job_outcome=0,
        duration_seconds=GREATEST(0.0,%s-(SELECT started_at FROM verification_jobs WHERE job_id=%s))
        WHERE job_id=%s AND epoch=(SELECT lease_epoch FROM verification_jobs WHERE job_id=%s)
          AND finished_at IS NULL""", (now, now, job_id, job_id, job_id))
    last = conn.execute("""SELECT env_result_json FROM verification_attempts WHERE job_id=%s
        AND env_result_json IS NOT NULL ORDER BY epoch DESC LIMIT 1""", (job_id,)).fetchone()
    if last:
        result = VerifyResult(**json.loads(last[0]))
        if result.execution_class == "ENV_FAULT":
            job = conn.execute("SELECT max_attempts FROM verification_jobs WHERE job_id=%s", (job_id,)).fetchone()
            limit = env_fault_attempt_limit(job["max_attempts"])
            if env_fault_attempt_count(conn, job_id) < limit:
                defer_verification(conn, job_id, result)
                return result
            reason = (f"ENV_FAULT retry limit reached ({limit} attempts); "
                      "resubmit with a new submission_id or claim the node again")
            result.retryable = False
            # Defense in depth: a worker must not be able to park a terminal receipt.
            # The Host-side copy in service._sync_terminal_verification_job is what
            # actually clears these for receipts written by older attempts.
            result.verification_pending = False
            result.environment_unavailable = False
            result.suggested_action = reason
        status = "FAILED"
    else:
        result = VerifyResult.failure(backend, reason)
        result.execution_class = "TRANSPORT"
        result.retryable = True
        result.counts_toward_job_outcome = False
        result.suggested_action = "Retry the same request after a short backoff."
        status = "EXPIRED"
    conn.execute("""UPDATE verification_jobs SET status=%s,source='',completed_at=%s,result_json=%s,
        completion_digest=%s,execution_class=%s WHERE job_id=%s""",
        (status, now, json.dumps(result.receipt()), completion_digest, result.execution_class, job_id))
    _mark_job_submission(conn, job_id, "FAILED", reason)
    return result


def migrate_active_verifier_replicas(conn):
    rows = conn.execute("""SELECT job_id,source,replicas,replica_members FROM verification_jobs
        WHERE status IN ('QUEUED','CLAIMED') AND required_replicas>1 AND replicas!='[]'""").fetchall()
    for job in rows:
        replicas = json.loads(job["replicas"])
        members = json.loads(job["replica_members"])
        accepted = []
        for item, member in zip(replicas, members, strict=True):
            data = dict(item)
            data.pop("artifact_sha256", None)
            result = apply_execution_class(VerifyResult(**data), force=True, source=job["source"])
            if result.counts_toward_job_outcome:
                accepted.append((item, member))
            else:
                conn.execute("""UPDATE verification_attempts SET execution_class=%s, retryable=%s,
                    counts_toward_job_outcome=0, env_result_json=%s WHERE job_id=%s AND epoch=(
                    SELECT MAX(epoch) FROM verification_attempts WHERE job_id=%s AND member_id=%s
                    AND execution_class IS NOT DISTINCT FROM %s AND completion_digest IS NOT NULL AND env_result_json IS NULL
                )""", (result.execution_class, int(result.retryable), json.dumps(result.receipt(provenance=True)),
                       job["job_id"], job["job_id"], member, item.get("execution_class")))
        if len(accepted) != len(replicas):
            conn.execute("UPDATE verification_jobs SET replicas=%s,replica_members=%s WHERE job_id=%s",
                         (json.dumps([item for item, _ in accepted]),
                          json.dumps([member for _, member in accepted]), job["job_id"]))


class ProofMeshDB:
    def __init__(self, dsn=None, lease_ttl=None, *, initial_activity_ttl=None, read_only=False,
                 recover_submissions=False, schema=None, state_path=None, must_exist=False):
        """Open a blackboard.

        ``read_only=True`` opens a connection that refuses write transactions and
        never bootstraps the schema, so it cannot create tables, triggers or run
        ordered migrations. Combine it with ``must_exist=True`` for reporting
        commands: a missing database then fails with a clear error instead of being
        created as a side effect. Only a writable connection bootstraps and migrates.
        """
        self.lease_ttl = int(os.environ.get("PROOFMESH_LEASE_TTL", 1500) if lease_ttl is None else lease_ttl)
        if self.lease_ttl < 1:
            raise ValueError("lease_ttl must be at least one second")
        self.initial_activity_ttl = configured_timeout(initial_activity_ttl, "initial_activity_ttl", 600)
        self.lock = threading.RLock()
        self.closed = False
        self.verification_changed = threading.Condition(self.lock)
        self.read_only = bool(read_only)
        self.dsn = resolve_database_url(dsn)
        raw_schema = schema if schema is not None else (os.environ.get("PROOFMESH_DB_SCHEMA") or None)
        self.schema = validate_schema_name(raw_schema) if raw_schema else None
        self.path = Path(state_path).expanduser().resolve() if state_path else None
        self.pool = PGConnectionPool(self.dsn, schema=self.schema, create_schema=not (self.read_only or must_exist))
        self._local = threading.local()
        if must_exist:
            try:
                with self.transaction(write=False) as conn:
                    if self.schema:
                        exists = conn.execute(
                            "SELECT 1 FROM information_schema.schemata WHERE schema_name=%s",
                            (self.schema,),
                        ).fetchone()
                        if exists is None:
                            raise ValueError(f"database does not exist: {self.schema}")
                    table_exists = conn.execute(
                        "SELECT 1 FROM information_schema.tables "
                        "WHERE table_schema = current_schema() AND table_name = 'tasks'"
                    ).fetchone()
                    if table_exists is None:
                        raise ValueError(f"database does not exist: {self.schema or 'public'}")
            except BaseException:
                self.close()
                raise
        if not self.read_only:
            self._bootstrap_schema(recover_submissions=recover_submissions)

    def _bootstrap_schema(self, *, recover_submissions=False):
        with self.transaction(write=True) as conn:
            conn.executescript(PG_HELPER_FUNCTIONS + SCHEMA + broadcasts.SCHEMA + TRIGGERS)
            # Ordered migrations for databases created by an older build; a fresh
            # schema already has the current DDL and survives them untouched.
            applied_migrations = migrations.apply_pending(conn)
            if self.path is not None:
                goldbach_policy.import_legacy_settings(conn, self.path)
            if applied_migrations:
                # A migration may have reshaped a table a trigger references, so
                # refresh the trigger definitions against the final shape.
                conn.executescript(TRIGGERS)
            logging.getLogger(__name__).debug(
                "schema version %s; %s migration(s) applied on this start",
                migrations.current_version(conn), len(applied_migrations))
            conn.execute("""INSERT INTO verifier_worker_owners(worker_id,member_id)
                SELECT worker_id,member_id FROM verifier_workers ON CONFLICT DO NOTHING""")
            conn.execute("""UPDATE replan_proposals SET status='SUPERSEDED'
                WHERE status='PENDING' AND EXISTS (
                    SELECT 1 FROM nodes n WHERE n.node_id=replan_proposals.target_node_id
                    AND (n.status='PRUNED' OR n.version!=replan_proposals.target_version)
                )""")
            migrate_active_verifier_replicas(conn)
            if recover_submissions:
                reconcile_submission_attempts(conn)
            now = time.time()
            for node in conn.execute("""SELECT * FROM nodes n WHERE status='LEASED' AND NOT EXISTS (
                    SELECT 1 FROM contribution_sessions s WHERE s.node_id=n.node_id AND s.lease_epoch=n.lease_epoch
                    AND s.outcome='ACTIVE')"""):
                start = min(now, node["lease_expires_at"])
                start_session(conn, node, node["lease_epoch"], node["claimed_by"], node["model_id"],
                              node["model_family"] or "unknown", node["harness"] or "unknown",
                              node["harness_version"], start)

    @contextmanager
    def transaction(self, write: bool = True, lock: str = "schema", lock_key: str | None = None):
        """Open a transaction with a schema lock, a task lock, or no advisory lock.

        Task and schema locks are independent. Read-only transactions acquire
        neither. Nested calls validate their arguments and use a savepoint
        within the outer transaction's lock scope.
        """
        if lock not in ("schema", "task", "none"):
            raise ValueError(f"invalid transaction lock {lock!r} (expected 'schema', 'task', or 'none')")
        if lock == "task" and (not isinstance(lock_key, str) or not lock_key):
            raise ValueError("lock='task' requires a non-empty lock_key")
        if write and self.read_only:
            raise PermissionError("read-only database connections cannot start write transactions")
        active = getattr(self._local, "active", None)
        if active is not None:
            pg_conn, active_write, depth = active
            if write and not active_write:
                raise PermissionError("cannot upgrade read-only transaction to read-write")
            sp = f"pm_sp_{depth}"
            pg_conn.execute(f"SAVEPOINT {sp}")
            self._local.active = (pg_conn, active_write, depth + 1)
            try:
                yield pg_conn
                pg_conn.execute(f"RELEASE SAVEPOINT {sp}")
            except BaseException:
                try:
                    pg_conn.execute(f"ROLLBACK TO SAVEPOINT {sp}")
                except Exception:
                    pass
                raise
            finally:
                self._local.active = (pg_conn, active_write, depth)
            return

        raw = self.pool.acquire()
        pg_conn = PGConnection(raw)
        discard = False
        try:
            raw.execute("BEGIN" if write else "BEGIN TRANSACTION READ ONLY")
            try:
                if write and lock == "schema":
                    raw.execute("SELECT pg_advisory_xact_lock(hashtext(current_schema()))")
                elif write and lock == "task":
                    raw.execute(
                        "SELECT pg_advisory_xact_lock(hashtextextended("
                        "json_build_array(current_schema(), 'task', %s::text)::text, 0))",
                        (lock_key,),
                    )
                self._local.active = (pg_conn, bool(write), 1)
                yield pg_conn
                raw.execute("COMMIT")
            except BaseException:
                try:
                    raw.execute("ROLLBACK")
                except Exception:
                    discard = True
                raise
            finally:
                self._local.active = None
        except BaseException:
            if raw.broken or raw.closed:
                discard = True
            raise
        finally:
            self.pool.release(raw, discard=discard)

    @contextmanager
    def try_session_lock(self, namespace: str, key: str):
        """Try a schema-scoped lock on a separate session without opening a transaction."""
        raw = self.pool.acquire()
        lock_id = "hashtextextended(json_build_array(current_schema(), %s::text, %s::text)::text, 0)"
        params = (namespace, key)
        discard = True
        try:
            acquired = raw.execute(f"SELECT pg_try_advisory_lock({lock_id})", params).fetchone()[0]
            if not acquired:
                discard = False
                yield False
                return
            try:
                yield True
            finally:
                unlocked = raw.execute(f"SELECT pg_advisory_unlock({lock_id})", params).fetchone()[0]
                discard = not unlocked
        finally:
            self.pool.release(raw, discard=discard)

    def reclaim_expired_leases(self, now=None):
        """Expire leases, jobs and explorations whose deadlines have passed.

        This is housekeeping for a Host, so it is a no-op on a connection opened
        with ``read_only=True``. Reporting commands reuse the service layer's read
        methods, which call this before reading a snapshot, and a read-only CLI
        must never write: the Host that owns the board keeps reclaiming, and the
        CLI reports whatever state it finds.
        """
        if self.read_only:
            return 0
        reclaim_started = time.monotonic()
        expired_any_jobs = False
        with self.transaction() as conn:
            now = time.time() if now is None else now
            broadcasts.apply_grace(conn, now)
            expired_explorations = _reclaim_expired_explorations(conn, now)
            expired = conn.execute("""
                SELECT node_id, lease_epoch, claimed_by,
                       CASE WHEN lease_expires_at = initial_activity_deadline_at
                            THEN 'EXPIRED_INITIAL_INACTIVITY' ELSE 'EXPIRED' END AS outcome
                FROM nodes WHERE status='LEASED' AND lease_expires_at<=%s
            """, (now,)).fetchall()
            conn.executemany("""UPDATE nodes SET status='OPEN', claimed_by=NULL, lease_expires_at=NULL
                WHERE node_id=%s""", ((row["node_id"],) for row in expired))
            conn.executemany("""UPDATE contribution_sessions SET outcome=%s, ended_at=%s,
                active_seconds=GREATEST(0.0,last_activity_at-started_at)
                WHERE node_id=%s AND lease_epoch=%s AND outcome='ACTIVE'""",
                ((row["outcome"], now, row["node_id"], row["lease_epoch"]) for row in expired))
            conn.executemany("""UPDATE submission_attempts SET state='FAILED',
                error='Lease expired before the submission completed',updated_at=%s
                WHERE node_id=%s AND lease_epoch=%s AND agent_id=%s AND state IN ('QUEUED','RUNNING')""",
                ((now, row["node_id"], row["lease_epoch"], row["claimed_by"]) for row in expired))
            for row in expired:
                jobs = conn.execute("""SELECT job_id,kind,backend,attempts,attempt_class_history,lease_epoch,worker_id,started_at
                    FROM verification_jobs WHERE status IN ('QUEUED','CLAIMED') AND submission_id IS NOT NULL
                      AND node_id=%s
                      AND submission_lease_epoch=%s AND submission_agent_id=%s""",
                                    (row["node_id"], row["lease_epoch"], row["claimed_by"])).fetchall()
                for job in jobs:
                    backend = "docker" if job["kind"] == "L2" else job["backend"]
                    failure = VerifyResult.failure(backend, "lease expired before remote verification completed")
                    failure.execution_class = "TRANSPORT"
                    failure.retryable = True
                    failure.counts_toward_job_outcome = False
                    failure.suggested_action = "Retry from a current lease with a new submission_id."
                    history = json.loads(job["attempt_class_history"] or "[]")
                    if not isinstance(history, list):
                        history = []
                    history.append(dict(worker_id=job["worker_id"], attempt=job["attempts"], execution_class="TRANSPORT",
                                        retryable=True, counts_toward_job_outcome=False, at=now,
                                        reason="prover lease expired"))
                    conn.execute("""UPDATE verification_attempts SET finished_at=%s,execution_class='TRANSPORT',
                        retryable=1,counts_toward_job_outcome=0,duration_seconds=%s WHERE job_id=%s AND epoch=%s AND finished_at IS NULL""",
                                 (now, max(0, now - job["started_at"]) if job["started_at"] is not None else None,
                                  job["job_id"], job["lease_epoch"]))
                    conn.execute("""UPDATE verification_jobs SET status='EXPIRED',source='',completed_at=%s,
                        result_json=%s,execution_class='TRANSPORT',attempt_class_history=%s WHERE job_id=%s""",
                                 (now, json.dumps(failure.receipt()), json.dumps(history[-64:]), job["job_id"]))
                    expired_any_jobs = True
        if expired_any_jobs:
            with self.lock:
                self.verification_changed.notify_all()
        for row in expired:
            logging.getLogger(__name__).info("reclaimed expired lease %s", row["node_id"])
        if expired_explorations:
            logging.getLogger(__name__).info("reclaimed %s expired explorations", expired_explorations)
        if expired or expired_explorations or expired_any_jobs:
            from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled

            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="pm-python-host",
                    layer="data",
                    flow="pg_sre",
                    stage="db.py.reclaim",
                    outcome="ok",
                    elapsed_ms=(time.monotonic() - reclaim_started) * 1000.0,
                    detail={
                        "op": "reclaim_expired_leases",
                        "expired_nodes": len(expired),
                        "expired_explorations": expired_explorations,
                        "expired_any_jobs": expired_any_jobs,
                    },
                )
        self.reclaim_expired_verification_jobs(now)
        return len(expired)

    def reclaim_expired_verification_jobs(self, now=None, cooldown_seconds=None):
        reclaim_started = time.monotonic()
        if cooldown_seconds is None:
            cooldown_seconds = getattr(self, "lease_cooldown_seconds", 0)
        health_events = []
        with self.transaction() as conn:
            now = time.time() if now is None else now
            can_retry = f"({VERIFICATION_RETRY_BUDGET} OR ({DEFERRED_VERIFICATION}))"
            expiring = conn.execute(f"""SELECT job_id,worker_id,attempts,attempt_class_history,started_at,
                {can_retry} AS can_retry FROM verification_jobs
                WHERE status='CLAIMED' AND lease_expires_at<=%s""", (now,)).fetchall()
            expiring_workers = {}
            for job in expiring:
                worker_id = job["worker_id"]
                if worker_id is not None:
                    expiring_workers[worker_id] = expiring_workers.get(worker_id, 0) + 1
                history = json.loads(job["attempt_class_history"] or "[]")
                if not isinstance(history, list):
                    history = []
                history.append(dict(worker_id=worker_id, attempt=job["attempts"],
                                    execution_class="TRANSPORT", retryable=True,
                                    counts_toward_job_outcome=False, at=now))
                conn.execute("""UPDATE verification_jobs SET execution_class='TRANSPORT',attempt_class_history=%s
                    WHERE job_id=%s""", (json.dumps(history[-64:], sort_keys=True), job["job_id"]))
                conn.execute("""UPDATE verification_attempts SET duration_seconds=%s
                    WHERE job_id=%s AND epoch=%s AND finished_at IS NULL""",
                             (max(0, now - job["started_at"]) if job["started_at"] is not None else None,
                              job["job_id"], job["attempts"]))
                if job["can_retry"]:
                    _mark_job_submission(conn, job["job_id"], "QUEUED")
            conn.execute("""UPDATE verification_attempts SET expired=1,finished_at=%s,execution_class='TRANSPORT',
                retryable=1,counts_toward_job_outcome=0
                WHERE (job_id,epoch) IN (SELECT job_id,lease_epoch FROM verification_jobs
                WHERE status='CLAIMED' AND lease_expires_at<=%s)""", (now, now))
            retried = conn.execute(f"""UPDATE verification_jobs SET status='QUEUED', worker_id=NULL,
                worker_member_id=NULL, worker_admission=NULL, claim_id=NULL, started_at=NULL, lease_expires_at=NULL, affinity_until=NULL
                WHERE status='CLAIMED' AND lease_expires_at<=%s
                AND {can_retry}""", (now,)).rowcount
            exhausted = conn.execute(f"""SELECT job_id,kind,backend,status
                FROM verification_jobs
                WHERE (status='CLAIMED' AND lease_expires_at<=%s AND NOT {can_retry})
                   OR (status='QUEUED' AND expires_at IS NOT NULL AND expires_at<=%s)""", (now, now)).fetchall()
            exhausted_ids = {job["job_id"] for job in exhausted}
            for job in conn.execute(f"""SELECT job_id,kind,backend,status,max_attempts
                    FROM verification_jobs WHERE status='QUEUED' AND {DEFERRED_VERIFICATION}"""):
                if (job["job_id"] not in exhausted_ids
                        and env_fault_attempt_count(conn, job["job_id"]) >= env_fault_attempt_limit(job["max_attempts"])):
                    exhausted.append(job)
                    exhausted_ids.add(job["job_id"])
            for job in exhausted:
                backend = "docker" if job["kind"] == "L2" else job["backend"]
                reason = ("verification job expired in queue" if job["status"] == "QUEUED"
                          else "verification job lease expired after max attempts")
                finish_verification_failure(conn, job["job_id"], now, backend, reason)
            for worker_id, losses in expiring_workers.items():
                cooldown_until = now + cooldown_seconds if cooldown_seconds > 0 else None
                worker = conn.execute("""UPDATE verifier_workers SET expired_leases=expired_leases+%s,last_expiry_at=%s,
                    jobs_failed_transport=jobs_failed_transport+%s WHERE worker_id=%s
                    RETURNING expired_leases,cooldown_until""", (losses, now, losses, worker_id)).fetchone()
                if (worker and cooldown_until is not None and worker["expired_leases"] >= LEASE_COOLDOWN_THRESHOLD
                        and (worker["cooldown_until"] or 0) <= now):
                    conn.execute("""UPDATE verifier_workers SET cooldown_until=%s,cooldown_reason='LEASE_EXPIRY',cooldown_note=NULL
                        WHERE worker_id=%s""", (cooldown_until, worker_id))
                    health_events.append(record_event(conn, worker_id, now, "AUTO_COOLDOWN", "LEASE_EXPIRY",
                                                      until=cooldown_until, previous_until=worker["cooldown_until"]))
            expired_certificates = expire_certificate_jobs(conn, now)
            build_retried = conn.execute("""UPDATE module_build_jobs SET status='QUEUED',worker_id=NULL,
                lease_expires_at=NULL,updated_at=%s WHERE status='CLAIMED' AND lease_expires_at<=%s
                AND attempts<3""", (now, now)).rowcount
            build_failed = conn.execute("""UPDATE module_build_jobs SET status='FAILED',
                diagnostic='module build lease expired',worker_id=NULL,lease_expires_at=NULL,updated_at=%s
                WHERE status='CLAIMED' AND lease_expires_at<=%s AND attempts>=3""", (now, now)).rowcount
            changed = bool(retried or exhausted or expired_certificates or build_retried or build_failed)
        if changed:
            from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled

            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="pm-python-host",
                    layer="data",
                    flow="pg_sre",
                    stage="db.py.reclaim",
                    outcome="ok",
                    elapsed_ms=(time.monotonic() - reclaim_started) * 1000.0,
                    anomaly_flags=["epoch_vs_attempts_mismatch"] if expiring else [],
                    detail={
                        "op": "reclaim_expired_verification_jobs",
                        "expiring_jobs": len(expiring),
                        "retried": retried,
                        "exhausted": len(exhausted),
                        "expired_certificates": expired_certificates,
                        "build_retried": build_retried,
                        "build_failed": build_failed,
                    },
                )
            with self.lock:
                self.verification_changed.notify_all()
        for event in health_events:
            log_event(event)
        return retried + len(exhausted) + build_retried + build_failed

    def reclaim_expired_module_builds(self, now=None):
        with self.transaction() as conn:
            now = time.time() if now is None else now
            retried = conn.execute("""UPDATE module_build_jobs SET status='QUEUED',worker_id=NULL,
                lease_expires_at=NULL,updated_at=%s WHERE status='CLAIMED' AND lease_expires_at<=%s
                AND attempts<3""", (now, now)).rowcount
            failed = conn.execute("""UPDATE module_build_jobs SET status='FAILED',
                diagnostic='module build lease expired',worker_id=NULL,lease_expires_at=NULL,updated_at=%s
                WHERE status='CLAIMED' AND lease_expires_at<=%s AND attempts>=3""", (now, now)).rowcount
        if retried or failed:
            with self.lock:
                self.verification_changed.notify_all()
        return retried + failed

    def close(self):
        with self.lock:
            self.closed = True
        self.pool.close()
