"""Keep the Python checkpoint order on failed verification and successful retry."""

import sqlite3
from contextlib import closing

import pytest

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
