"""Transaction-boundary regressions for the one-time migration tool."""

import sqlite3
from contextlib import closing

import pytest
from psycopg.errors import LockNotAvailable

from scripts import migrate_sqlite_to_pg as migration


@pytest.fixture
def sqlite_source(tmp_path):
    path = tmp_path / "source.sqlite3"
    with closing(sqlite3.connect(path)) as source, source:
        source.executescript("""
            CREATE TABLE runtime_settings (
                name TEXT PRIMARY KEY, value TEXT NOT NULL, version INTEGER NOT NULL
            );
            INSERT INTO runtime_settings VALUES ('fixture', 'source', 1);
            CREATE TABLE proposal_attempts (member_key TEXT NOT NULL, created_at REAL NOT NULL);
            INSERT INTO proposal_attempts VALUES ('fixture-member', 1.0);
            CREATE TABLE global_notices (
                id INTEGER PRIMARY KEY, publisher TEXT NOT NULL, request_key TEXT NOT NULL,
                audience TEXT NOT NULL, body TEXT NOT NULL, level TEXT NOT NULL,
                public INTEGER NOT NULL, action TEXT NOT NULL,
                created_at REAL NOT NULL, starts_at REAL NOT NULL
            );
            INSERT INTO global_notices VALUES
                (55, 'fixture', 'notice', 'agent', 'sample', 'info', 0, 'inform', 1.0, 1.0);
        """)
    return path


def test_verification_failure_rolls_back_data_and_existing_sequences(pg_db, sqlite_source, monkeypatch):
    options = dict(sqlite_path=sqlite_source, database_url=pg_db.dsn, schema=pg_db.schema)
    with pg_db.transaction() as conn:
        conn.execute("SELECT setval('global_notices_id_seq', 37, true)")

    original_copy = migration.copy_table_to_pg

    def corrupt_copy(sq_conn, pg_cur, table_spec, *args, **kwargs):
        copied = original_copy(sq_conn, pg_cur, table_spec, *args, **kwargs)
        if table_spec.name == "runtime_settings":
            pg_cur.execute("UPDATE runtime_settings SET value = 'different' WHERE name = 'fixture'")
        return copied

    checkpoints = []
    monkeypatch.setattr(migration, "is_checkpoint_enabled", lambda: True)
    monkeypatch.setattr(migration, "emit_checkpoint", lambda **event: checkpoints.append(event))
    with monkeypatch.context() as failure:
        failure.setattr(migration, "copy_table_to_pg", corrupt_copy)
        code, report = migration.run_migration(**options)

    assert code == 1
    assert report["verification"]["tables"]["runtime_settings"]["ok"] is False
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT COUNT(*) FROM runtime_settings").fetchone()[0] == 0
        assert conn.execute("SELECT COUNT(*) FROM global_notices").fetchone()[0] == 0
        sequence = conn.execute("SELECT last_value, is_called FROM global_notices_id_seq").fetchone()
        assert tuple(sequence) == (37, True)
    assert [(event["detail"]["phase"], event["outcome"]) for event in checkpoints] == [
        ("verify", "error"),
    ]

    checkpoints.clear()
    code, report = migration.run_migration(**options)
    assert code == 0, report
    assert report["verification"]["ok"]
    assert report["verification"]["sequences"]["global_notices.id"]["next_value"] == 56
    assert [(event["detail"]["phase"], event["outcome"]) for event in checkpoints] == [
        ("verify", "ok"),
        ("commit", "ok"),
    ]
    code, report = migration.run_migration(**options, verify_only=True)
    assert code == 0, report


def test_migration_rejects_rows_committed_after_the_read_only_precheck(pg_db, sqlite_source, monkeypatch):
    original_check = migration._non_empty_pg_tables
    first_check = True

    def insert_after_precheck(cur, pg_schema):
        nonlocal first_check
        result = original_check(cur, pg_schema)
        if first_check:
            assert result == {}
            first_check = False
            # This independent writer deliberately does not take the schema advisory lock.
            with pg_db.transaction(lock="none") as conn:
                conn.execute("INSERT INTO proposal_attempts VALUES ('fixture-member', 1.0)")
        return result

    monkeypatch.setattr(migration, "_non_empty_pg_tables", insert_after_precheck)
    code, report = migration.run_migration(
        sqlite_path=sqlite_source, database_url=pg_db.dsn, schema=pg_db.schema,
    )

    assert code == 1
    assert any("Non-empty tables: proposal_attempts (1 rows)" in error for error in report["errors"])
    assert report["migration"] is None
    with pg_db.transaction(write=False) as conn:
        assert conn.execute("SELECT COUNT(*) FROM proposal_attempts").fetchone()[0] == 1
        assert conn.execute("SELECT COUNT(*) FROM runtime_settings").fetchone()[0] == 0


def test_locked_recheck_blocks_writers_without_the_advisory_lock(pg_db, sqlite_source, monkeypatch):
    original_check = migration._non_empty_pg_tables
    checks = 0

    def probe_table_lock(cur, pg_schema):
        nonlocal checks
        result = original_check(cur, pg_schema)
        checks += 1
        if checks == 2:
            with pytest.raises(LockNotAvailable), pg_db.transaction(lock="none") as conn:
                conn.execute("SET LOCAL lock_timeout = '100ms'")
                conn.execute("INSERT INTO proposal_attempts VALUES ('concurrent-writer', 1.0)")
        return result

    monkeypatch.setattr(migration, "_non_empty_pg_tables", probe_table_lock)
    code, report = migration.run_migration(
        sqlite_path=sqlite_source, database_url=pg_db.dsn, schema=pg_db.schema,
    )

    assert code == 0, report
    assert checks == 2


@pytest.mark.parametrize("has_owner_table", [False, True])
def test_worker_owner_backfill(pg_db, sqlite_source, has_owner_table):
    with closing(sqlite3.connect(sqlite_source)) as source, source:
        source.executescript("""
            CREATE TABLE verifier_workers (
                worker_id TEXT PRIMARY KEY, member_id TEXT, backend TEXT, last_heartbeat_at REAL
            );
            INSERT INTO verifier_workers VALUES
                ('active', 'current', 'lean', 2), ('anonymous', NULL, 'lean', 3);
        """)
        if has_owner_table:
            source.executescript("""
                CREATE TABLE verifier_worker_owners (
                    worker_id TEXT PRIMARY KEY, member_id TEXT, first_seen_at REAL
                );
                INSERT INTO verifier_worker_owners VALUES
                    ('active', 'original', 1), ('retired', 'historical', 0);
            """)

    options = dict(sqlite_path=sqlite_source, database_url=pg_db.dsn, schema=pg_db.schema)
    code, report = migration.run_migration(**options)
    assert code == 0, report
    with pg_db.transaction(write=False) as conn:
        owners = conn.execute("""SELECT worker_id, member_id, first_seen_at
            FROM verifier_worker_owners ORDER BY worker_id""")
        expected = [("active", "current", None), ("anonymous", None, None)]
        if has_owner_table:
            expected = [("active", "original", 1), ("anonymous", None, None), ("retired", "historical", 0)]
        assert [tuple(row) for row in owners] == expected

    code, report = migration.run_migration(**options, verify_only=True)
    assert code == 0, report
    with pg_db.transaction() as conn:
        conn.execute("UPDATE verifier_worker_owners SET member_id = 'changed' WHERE worker_id = 'anonymous'")
    code, report = migration.run_migration(**options, verify_only=True)
    assert code == 1, report
    assert not report["verification"]["tables"]["verifier_worker_owners"]["ok"]


@pytest.mark.parametrize("mode", ["DISABLE", "ENABLE", "ENABLE REPLICA", "ENABLE ALWAYS"])
def test_migration_preserves_event_capture_mode(pg_db, sqlite_source, mode):
    def capture_mode():
        with pg_db.transaction(write=False) as conn:
            return conn.execute("SELECT tgenabled FROM pg_trigger WHERE tgrelid='verification_jobs'::regclass "
                                "AND tgname='capture_verification_event'").fetchone()[0]

    assert capture_mode() == 'D'
    with pg_db.transaction() as conn:
        conn.execute(f"ALTER TABLE verification_jobs {mode} TRIGGER capture_verification_event")
    expected = capture_mode()
    code, report = migration.run_migration(sqlite_path=sqlite_source, database_url=pg_db.dsn, schema=pg_db.schema)
    assert code == 0, report
    assert capture_mode() == expected
