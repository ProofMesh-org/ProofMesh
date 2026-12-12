"""Canonical PostgreSQL 16 schema, migrations, triggers, and hot partial-index contract."""

from __future__ import annotations

import hashlib
import os
import secrets
import socket
import subprocess
import sys
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, closing
import json
from pathlib import Path

import psycopg
import pytest

from proofmesh import migrations

EXPECTED_PARTIAL_INDEXES = {
    "vjobs_queued_claim": ("verification_jobs", "status = 'QUEUED'"),
    "vjobs_queued_expires": ("verification_jobs", "status = 'QUEUED'"),
    "certificate_jobs_queued_claim": ("certificate_jobs", "status = 'QUEUED'"),
    "certificate_jobs_claimed_lease": ("certificate_jobs", "status = 'CLAIMED'"),
    "module_build_jobs_queued_claim": ("module_build_jobs", "status = 'QUEUED'"),
    "module_build_jobs_claimed_lease": ("module_build_jobs", "status = 'CLAIMED'"),
}

EXPECTED_TRIGGERS = {
    "summary_on_insert",
    "summary_on_update",
    "clear_participant_budget",
    "release_verifier_slot",
}


def test_rust_startup_checks_the_canonical_migration_definitions():
    manifest = Path(__file__).resolve().parents[1] / "rust/crates/pm-data/src/schema_bundle.json"
    from proofmesh import broadcasts, schema
    from proofmesh.db import TRIGGERS
    from proofmesh.pg import PG_HELPER_FUNCTIONS

    bundle = json.loads(manifest.read_text(encoding="utf-8"))
    assert bundle["base_schema"] == PG_HELPER_FUNCTIONS + schema.SCHEMA + broadcasts.SCHEMA + TRIGGERS
    assert bundle["triggers"] == TRIGGERS
    assert bundle["migration_table_sql"] == migrations.MIGRATION_TABLE_SQL
    assert bundle["migration_table_upgrade_sql"] == migrations.MIGRATION_TABLE_UPGRADE_SQL
    assert bundle["baseline"] == dict(version=migrations.BASELINE_VERSION, name=migrations.BASELINE_NAME,
                                      checksum=migrations.BASELINE_CHECKSUM)
    assert bundle["migrations"] == [
        {"version": item.version, "name": item.name, "sql": item.sql, "checksum": migrations.checksum_for(item.name, item.sql)}
        for item in migrations.MIGRATIONS
    ]


def test_schema_migrations_partial_indexes_and_drift_detection(pg_db):
    with pg_db.transaction(write=False) as conn:
        applied = migrations.applied_versions(conn)
        assert migrations.BASELINE_VERSION in applied
        assert 1 in applied
        indexes = {
            row[0]: (row[1], row[2])
            for row in conn.execute(
                "SELECT indexname, tablename, indexdef FROM pg_indexes WHERE schemaname = current_schema()"
            )
        }
        for name, (table, predicate) in EXPECTED_PARTIAL_INDEXES.items():
            assert name in indexes, f"missing partial index {name}"
            actual_table, indexdef = indexes[name]
            assert actual_table == table and "WHERE" in indexdef and predicate in indexdef

        triggers = {
            row[0]
            for row in conn.execute(
                "SELECT tgname FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid "
                "JOIN pg_namespace n ON n.oid = c.relnamespace "
                "WHERE n.nspname = current_schema() AND NOT t.tgisinternal"
            )
        }
        assert EXPECTED_TRIGGERS <= triggers

    # Re-applying missing migration 1 restores the partial indexes idempotently.
    with pg_db.transaction() as conn:
        for name in EXPECTED_PARTIAL_INDEXES:
            conn.execute(f"DROP INDEX IF EXISTS {name}")
        conn.execute(f"DELETE FROM {migrations.MIGRATION_TABLE} WHERE version = 1")

    from proofmesh.db import ProofMeshDB

    with closing(ProofMeshDB(pg_db.dsn, schema=pg_db.schema)) as reopened:
        with reopened.transaction(write=False) as conn:
            assert 1 in migrations.applied_versions(conn)
            present = {row[0] for row in conn.execute("SELECT indexname FROM pg_indexes WHERE schemaname = current_schema()")}
            assert set(EXPECTED_PARTIAL_INDEXES) <= present

    # Tampering with a recorded checksum must fail fast on startup.
    with pg_db.transaction() as conn:
        conn.execute(f"UPDATE {migrations.MIGRATION_TABLE} SET checksum = 'corrupted' WHERE version = 1")
    with pytest.raises(migrations.MigrationDriftError):
        ProofMeshDB(pg_db.dsn, schema=pg_db.schema)


@pytest.mark.parametrize("failure_first", [False, True], ids=["node-first", "failure-first"])
def test_concurrent_summary_changes_advance_cursor(pg_db, failure_first):
    summary = "SELECT change_id FROM node_summary_changes WHERE node_id='n' AND task_id='t'"
    node = "UPDATE nodes SET version=version+1 WHERE node_id='n'"
    failure = """INSERT INTO negative_cache(node_id, version, failure_class, strategy_fingerprint,
        tried_approach, lean_error_digest, verifiable_fact, recommended_action, model_family,
        compiler_fact, compiler_digest) VALUES ('n',1,'LOCAL_STUCK','','','','','','','','')"""
    with pg_db.transaction() as conn:
        conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) "
                     "VALUES ('t','M','True','[]','lean')")
        conn.execute("INSERT INTO nodes(node_id,task_id,statement,imports) VALUES ('n','t','True','[]')")
        initial = conn.execute(summary).fetchone()[0]

    # Independent writers use the runtime schema without the Python wrapper's advisory lock.
    options = f"-c search_path={pg_db.schema} -c statement_timeout=10000"
    with (
        psycopg.connect(pg_db.dsn, options=options) as first,
        psycopg.connect(pg_db.dsn, options=options, autocommit=True) as second,
    ):
        first_sql, second_sql = (failure, node) if failure_first else (node, failure)
        first.execute(first_sql)
        intermediate = first.execute(summary).fetchone()[0]
        assert intermediate > initial
        with ThreadPoolExecutor(max_workers=1) as executor:
            second_pid = second.info.backend_pid
            pending = executor.submit(second.execute, second_sql)
            try:
                deadline = time.monotonic() + 5
                while not first.execute("SELECT pg_backend_pid() = ANY(pg_blocking_pids(%s))",
                                        (second_pid,)).fetchone()[0]:
                    assert time.monotonic() < deadline, "second writer never waited for first writer"
                    time.sleep(0.01)
            finally:
                first.commit()
            pending.result()
        [(latest,)] = first.execute(summary).fetchall()
        assert latest > intermediate
        assert first.execute("SELECT version FROM nodes WHERE node_id='n'").fetchone() == (2,)
        assert first.execute("SELECT count(*) FROM negative_cache WHERE node_id='n'").fetchone() == (1,)


def test_db_reclaim_runs_cleanly_without_legacy_host(pg_db):
    assert pg_db.reclaim_expired_leases() == 0


# --- the migration 4/5 upgrade path (issue #286) ---------------------------
#
# The two tests below cover a database that a build which only knew migrations 1-3
# left behind.  A fresh schema cannot cover this: the base DDL always describes the
# *current* shape (``migrations.py``), so ``runtime_settings`` and the attribution
# columns exist there without migrations 4 and 5 ever running.  The upgrade path is
# therefore the only place those migrations are load-bearing, and it is the only
# place a rewritten or non-re-runnable migration 4/5 can hide from CI.

CURRENT_VERSIONS = (migrations.BASELINE_VERSION, *(m.version for m in migrations.MIGRATIONS))
PENDING_AFTER_THREE = [(m.version, m.name) for m in migrations.MIGRATIONS if m.version > 3]

SETTINGS_VERSION_CHECK = "CHECK ((version > 0))"


def columns(conn, table):
    """Column names of one table in this schema, in DDL order."""
    return [row[0] for row in conn.execute(
        "SELECT column_name FROM information_schema.columns "
        "WHERE table_schema = current_schema() AND table_name = %s ORDER BY ordinal_position",
        (table,))]


def exists(conn, name):
    """Look the object up in this schema only: an unqualified lookup follows search_path."""
    return conn.execute(
        "SELECT to_regclass(current_schema() || '.' || %s)", (name,)).fetchone()[0] is not None


def recorded_through_version_three(db):
    """Turn a migrated schema into the shape a build that only knew migrations 1-3 left.

    Because the base DDL is always the current shape, recreating the old database
    means removing exactly what migrations 4 and 5 add plus their version rows: that
    is what an older binary's last start left behind before this build upgrades it.
    """
    with db.transaction() as conn:
        conn.execute("DROP TABLE runtime_settings")
        conn.execute("ALTER TABLE verifier_workers DROP COLUMN hardware, DROP COLUMN hardware_at")
        conn.execute("ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness")
        conn.execute("DROP INDEX exploration_claim_attribution")
        conn.execute(f"DELETE FROM {migrations.MIGRATION_TABLE} WHERE version > 3")
        assert migrations.applied_versions(conn) == (0, 1, 2, 3)


def test_upgrade_from_migration_three_applies_all_pending_versions(pg_db):
    """A database recorded through migration 3 reaches the current version in one start, objects included."""
    recorded_through_version_three(pg_db)
    with pg_db.transaction() as conn:
        applied = migrations.apply_pending(conn)
        assert [(migration.version, migration.name) for migration in applied] == PENDING_AFTER_THREE
        # Fixed historical prefix, allowing append-only additions.
        assert PENDING_AFTER_THREE[:6] == [
            (4, "runtime-settings"),
            (5, "exploration-attribution"),
            (6, "bootstrap-data-repair"),
            (7, "verifier-hardware"),
            (8, "event-outbox"),
            (9, "event-results"),
        ]
        assert migrations.applied_versions(conn) == CURRENT_VERSIONS

        assert {"hardware", "hardware_at"} <= set(columns(conn, "verifier_workers"))

        # Migration 4 creates runtime_settings (proofmesh/schema/metadata.py SETTINGS_SQL).
        assert exists(conn, "runtime_settings")
        assert columns(conn, "runtime_settings") == ["name", "value", "version"]
        constraints = {
            name: definition for name, definition in conn.execute(
                "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint "
                "WHERE conrelid = (current_schema() || '.runtime_settings')::regclass")}
        assert constraints["runtime_settings_pkey"] == "PRIMARY KEY (name)"
        assert constraints["runtime_settings_version_check"] == SETTINGS_VERSION_CHECK

        # Migration 5 adds the attribution columns and the claimed-work index.
        attribution = {
            row[0]: (row[1], row[2], row[3]) for row in conn.execute(
                "SELECT column_name, data_type, is_nullable, column_default "
                "FROM information_schema.columns WHERE table_schema = current_schema() "
                "AND table_name = 'exploration_events' "
                "AND column_name IN ('model_id', 'harness')")}
        assert attribution == {
            "model_id": ("text", "NO", "'unknown'::text"),
            "harness": ("text", "NO", "'unknown'::text"),
        }
        indexdef = conn.execute(
            "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() "
            "AND indexname = 'exploration_claim_attribution'").fetchone()
        assert indexdef is not None, "migration 5 did not recreate its partial index"
        assert "USING btree (work_id, epoch)" in indexdef[0]
        assert "WHERE (kind = 'claimed'::text)" in indexdef[0]


def test_upgrade_replay_is_idempotent_and_enforces_the_settings_version(pg_db):
    """Restarting after the upgrade re-applies nothing, records nothing twice, and the
    CHECK(version>0) that migration 4 brings bites on the old database too."""
    recorded_through_version_three(pg_db)
    with pg_db.transaction() as conn:
        applied = migrations.apply_pending(conn)
        assert [(m.version, m.name) for m in applied] == PENDING_AFTER_THREE
        # Replay: apply_pending returns only what it applied, so the second start is a
        # no-op and every version stays recorded exactly once.
        assert migrations.apply_pending(conn) == ()
        records = [tuple(row) for row in conn.execute(
            f"SELECT version, count(*) FROM {migrations.MIGRATION_TABLE} "
            "GROUP BY version ORDER BY version")]
        assert records == [(version, 1) for version in CURRENT_VERSIONS]
        # migrations.py requires every migration to be re-runnable against the current
        # shape: replaying 4/5 by hand must not drop the table or clobber its rows.
        conn.execute(
            "INSERT INTO runtime_settings(name, value, version) VALUES('policy', '{}', 3)")
        for migration in applied:
            migration.run(conn)
        assert conn.execute(
            "SELECT version FROM runtime_settings WHERE name = 'policy'").fetchone()[0] == 3
    with pytest.raises(psycopg.errors.CheckViolation):
        with pg_db.transaction() as conn:
            conn.execute(
                "INSERT INTO runtime_settings(name, value, version) VALUES('zero', '{}', 0)")
    with pg_db.transaction() as conn:
        conn.execute(
            "INSERT INTO runtime_settings(name, value, version) VALUES('one', '{}', 1)")
        assert conn.execute("SELECT count(*) FROM runtime_settings").fetchone()[0] == 2


# Published v3.0.0. Use the released package for both the reference migration
# and the rollback reader, even when the working tree contains newer SQL.
RELEASE_COMMIT = "ef31e318d60a1030b9af24a958aa6f0e462f28d5"


@pytest.fixture
def migration_lab(tmp_path):
    binary = os.getenv("PROOFMESH_MIGRATION_TEST_HOST")
    if not binary:
        pytest.skip("set PROOFMESH_MIGRATION_TEST_HOST to run the release compatibility matrix")
    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    with psycopg.connect(dsn) as conn:
        assert conn.info.server_version // 10000 == 16
    release = tmp_path / "v3.0.0.zip"
    subprocess.run(["git", "archive", "--format=zip", "-o", release, RELEASE_COMMIT, "proofmesh"],
                   cwd=Path(__file__).resolve().parents[1], check=True)
    return Path(binary).resolve(), release


def release_db(lab, schema, *, read_only=False):
    _, release = lab
    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    source = """
import json, sys
from contextlib import closing
from proofmesh import goldbach_policy, __version__
from proofmesh.db import ProofMeshDB
assert __version__ == '3.0.0'
reader = sys.argv[1] == 'read'
with closing(ProofMeshDB(read_only=reader, must_exist=reader)) as db:
    if reader:
        print(json.dumps(goldbach_policy.snapshot(db)))
"""
    result = subprocess.run([sys.executable, "-c", source, "read" if read_only else "write"],
                            cwd=release.parent, check=True, text=True, stdout=subprocess.PIPE,
                            env=dict(os.environ, PYTHONPATH=str(release), PROOFMESH_DATABASE_URL=dsn,
                                     PROOFMESH_DB_SCHEMA=schema), timeout=45)
    if read_only:
        return json.loads(result.stdout)


def host_process(lab, schema, *args, **overrides):
    binary, _ = lab
    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    env = {k: v for k, v in os.environ.items() if not k.startswith("PROOFMESH_")}
    env.update(PROOFMESH_DATABASE_URL=dsn, PROOFMESH_DB_SCHEMA=schema,
               PROOFMESH_RUST_BACKEND="mock", **overrides)
    return subprocess.Popen([binary, *args], env=env)


def schema_snapshot(conn, *, include_times=False):
    """Compare catalog definitions and every row. Ignore only installation time across installs."""
    schema = conn.execute("SELECT current_schema()").fetchone()[0]
    assert schema.startswith("pm_matrix_")
    queries = {
        "columns": """SELECT table_name, column_name, data_type, is_nullable, column_default,
                             is_identity, identity_generation FROM information_schema.columns
                      WHERE table_schema=current_schema() ORDER BY table_name,ordinal_position""",
        "indexes": """SELECT tablename,indexname,indexdef FROM pg_indexes
                     WHERE schemaname=current_schema() ORDER BY tablename,indexname""",
        "constraints": """SELECT conrelid::regclass::text,conname,pg_get_constraintdef(oid)
                  FROM pg_constraint WHERE connamespace=current_schema()::regnamespace ORDER BY 1,2""",
        "triggers": """SELECT tgrelid::regclass::text,tgname,pg_get_triggerdef(t.oid)
                  FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid
                  WHERE c.relnamespace=current_schema()::regnamespace AND NOT tgisinternal ORDER BY 1,2""",
        "functions": """SELECT proname,pg_get_functiondef(oid) FROM pg_proc
                  WHERE pronamespace=current_schema()::regnamespace ORDER BY 1,2""",
    }
    result = {label: [tuple(v.replace(schema + '.', '@schema.') if isinstance(v, str) else v
                            for v in row) for row in conn.execute(query)] for label, query in queries.items()}
    for table, in conn.execute("SELECT tablename FROM pg_tables WHERE schemaname=current_schema() ORDER BY 1"):
        value = "to_jsonb(t)"
        if table == 'schema_migrations' and not include_times:
            value += " - 'applied_at'"
        query = psycopg.sql.SQL(f"SELECT ({value})::text FROM {{}} t ORDER BY 1").format(psycopg.sql.Identifier(table))
        result[table] = [row[0] for row in conn.execute(query)]
    for seq, in conn.execute("SELECT sequencename FROM pg_sequences WHERE schemaname=current_schema() ORDER BY 1"):
        result[seq] = conn.execute(psycopg.sql.SQL("SELECT last_value,is_called FROM {}").format(
            psycopg.sql.Identifier(seq))).fetchone()
    return result


def seed_history(conn, historical):
    conn.execute("INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend) "
                 "VALUES ('fixture','Fixture','synthetic','[]','mock')")
    conn.execute("INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at) "
                 "VALUES ('fixture','fixture','host','note','fixture','synthetic text',123)")
    conn.execute("INSERT INTO runtime_settings VALUES ('pool','{\"focus_limit\":2,\"ids\":[\"fixture\"]}',4)")
    if historical:
        conn.execute("DELETE FROM schema_migrations WHERE version>=6")
        conn.execute("UPDATE schema_migrations SET checksum='' WHERE version=1")
        conn.execute("ALTER TABLE verifier_workers DROP COLUMN hardware, DROP COLUMN hardware_at")
        conn.execute("INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at) "
                     "VALUES ('fixture-worker','fixture-member','mock',123)")


def schema_connection(dsn, schema):
    return psycopg.connect(dsn, options=f"-c search_path={schema}", autocommit=True)


@pytest.mark.parametrize('scenario', ['empty', 'v3-release', 'historical-data'])
def test_release_migration_matrix(migration_lab, scenario):
    from proofmesh.pg import temporary_schema

    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    snapshots = []
    for implementation in ('released-python', 'current-rust'):
        with temporary_schema(dsn, prefix='pm_matrix') as (_, schema), schema_connection(dsn, schema) as conn:
            if scenario != 'empty':
                release_db(migration_lab, schema)
                seed_history(conn, scenario == 'historical-data')
            if implementation == 'released-python':
                release_db(migration_lab, schema)
                # The released binary owns v0..7. Apply only the post-release deltas
                # to the reference before comparing the complete catalogs and rows.
                assert conn.execute('SELECT max(version) FROM schema_migrations').fetchone() == (7,)
                with conn.transaction():
                    for delta in migrations.MIGRATIONS[7:]:
                        conn.execute(delta.sql)
                        conn.execute('INSERT INTO schema_migrations(version,name,checksum,applied_at) VALUES (%s,%s,%s,0)',
                                     (delta.version, delta.name, delta.checksum()))
            else:
                with host_process(migration_lab, schema, '--migrate') as process:
                    assert process.wait(timeout=45) == 0
            snapshot = schema_snapshot(conn)
            assert len(snapshot['schema_migrations']) == len(CURRENT_VERSIONS)
            if scenario == 'historical-data':
                assert conn.execute("SELECT worker_id,member_id FROM verifier_worker_owners").fetchall() == [
                    ('fixture-worker', 'fixture-member')]
            old_read = release_db(migration_lab, schema, read_only=True)
            assert old_read['candidates'] == ([] if scenario == 'empty' else ['fixture'])
            assert old_read['pool_version'] == (0 if scenario == 'empty' else 4)
            snapshots.append(snapshot)
    assert snapshots[0] == snapshots[1]
    digest = hashlib.sha256(json.dumps(snapshots[1], sort_keys=True).encode()).hexdigest()
    print(f"{scenario}: {digest}")


def blocked_by(conn, blocker, count=1):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        matches = conn.execute("SELECT pid FROM pg_stat_activity WHERE %s=ANY(pg_blocking_pids(pid))",
                               (blocker,)).fetchall()
        if len(matches) == count:
            return matches[0][0]
        time.sleep(0.05)
    pytest.fail('migration did not reach the controlled PostgreSQL lock')


def test_release_migration_cancel_and_retry(migration_lab):
    from proofmesh.pg import temporary_schema

    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    with temporary_schema(dsn, prefix='pm_matrix') as (_, schema), schema_connection(dsn, schema) as conn:
        release_db(migration_lab, schema)
        seed_history(conn, historical=True)
        # Stop inside the last INSERT, after v6's repair and v7's ALTER TABLE.
        conn.execute("""CREATE FUNCTION pause_last_migration() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN PERFORM pg_advisory_xact_lock(hashtext(current_schema()),7); RETURN NEW; END $$""")
        conn.execute(f"""CREATE TRIGGER pause_latest BEFORE INSERT ON schema_migrations FOR EACH ROW
                      WHEN (NEW.version={CURRENT_VERSIONS[-1]}) EXECUTE FUNCTION pause_last_migration()""")
        before = schema_snapshot(conn, include_times=True)
        conn.execute('SELECT pg_advisory_lock(hashtext(current_schema()),7)')
        with host_process(migration_lab, schema, '--migrate') as process:
            try:
                victim = blocked_by(conn, conn.info.backend_pid)
                assert conn.execute('SELECT pg_cancel_backend(%s)', (victim,)).fetchone() == (True,)
                assert process.wait(timeout=15) == 1
            finally:
                conn.execute('SELECT pg_advisory_unlock(hashtext(current_schema()),7)')
        assert schema_snapshot(conn, include_times=True) == before
        with host_process(migration_lab, schema, '--migrate') as process:
            assert process.wait(timeout=45) == 0
        assert conn.execute('SELECT member_id FROM verifier_worker_owners').fetchall() == [('fixture-member',)]
        assert conn.execute('SELECT max(version) FROM schema_migrations').fetchone() == (CURRENT_VERSIONS[-1],)


def test_release_migration_backup_restore(migration_lab, tmp_path):
    from proofmesh.pg import temporary_schema

    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    with temporary_schema(dsn, prefix='pm_matrix') as (_, schema), schema_connection(dsn, schema) as conn:
        release_db(migration_lab, schema)
        seed_history(conn, historical=True)
        before = schema_snapshot(conn, include_times=True)
        # Pass connection credentials through libpq environment, never argv.
        env = os.environ.copy()
        for option in psycopg.pq.Conninfo.parse(dsn.encode()):
            if option.val is not None and option.envvar:
                env[option.envvar.decode()] = option.val.decode()
        archive = tmp_path / 'pre-upgrade.dump'
        subprocess.run(['pg_dump', '--format=custom', '--schema', schema, '--file', archive],
                       env=env, check=True, timeout=60)
        with host_process(migration_lab, schema, '--migrate') as process:
            assert process.wait(timeout=45) == 0
        assert schema_snapshot(conn, include_times=True) != before
        conn.execute(psycopg.sql.SQL('DROP SCHEMA {} CASCADE').format(psycopg.sql.Identifier(schema)))
        subprocess.run(['pg_restore', '--single-transaction', '--exit-on-error', '--no-owner',
                        '--no-acl', '--dbname', conn.info.dbname, archive], check=True, env=env, timeout=60)
        assert schema_snapshot(conn, include_times=True) == before
        assert release_db(migration_lab, schema, read_only=True)['candidates'] == ['fixture']


def test_release_migration_concurrent_hosts(migration_lab):
    from proofmesh.pg import temporary_schema

    dsn = os.environ["PROOFMESH_DATABASE_URL"]
    with temporary_schema(dsn, prefix='pm_matrix') as (_, schema), schema_connection(dsn, schema) as conn:
        # Hold the migration lock until both processes are live and queued.
        conn.execute('SELECT pg_advisory_lock(hashtext(current_schema()))')
        with ExitStack() as stack:
            migrators = [stack.enter_context(host_process(migration_lab, schema, '--migrate')) for _ in range(2)]
            try:
                blocked_by(conn, conn.info.backend_pid, count=2)
            finally:
                conn.execute('SELECT pg_advisory_unlock(hashtext(current_schema()))')
            assert [p.wait(timeout=45) for p in migrators] == [0, 0]
        before = schema_snapshot(conn, include_times=True)
        with ExitStack() as stack:
            hosts = []
            token = secrets.token_urlsafe()
            for _ in range(2):
                with socket.socket() as sock:
                    sock.bind(('127.0.0.1', 0))
                    port = sock.getsockname()[1]
                process = stack.enter_context(host_process(migration_lab, schema,
                        PROOFMESH_RUST_BIND=f'127.0.0.1:{port}', PROOFMESH_RUST_HOST_TOKEN=token))
                stack.callback(process.terminate)
                hosts.append((process, port))
            for process, port in hosts:
                deadline = time.monotonic() + 20
                request = urllib.request.Request(f'http://127.0.0.1:{port}/api/health',
                                                 headers={'Authorization': f'Bearer {token}'})
                while time.monotonic() < deadline:
                    assert process.poll() is None, 'pm-host exited during startup'
                    try:
                        with urllib.request.urlopen(request, timeout=1) as health:
                            assert health.status == 200
                            break
                    except ConnectionError:
                        pass
                    except urllib.error.URLError as exc:
                        if not isinstance(exc.reason, ConnectionRefusedError):
                            raise
                    time.sleep(0.05)
                else:
                    pytest.fail('pm-host did not serve /api/health')
        assert schema_snapshot(conn, include_times=True) == before
