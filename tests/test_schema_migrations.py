"""Ordered schema migrations: recording, idempotency and upgrade paths."""

from contextlib import closing

import pytest

from proofmesh import migrations
from proofmesh.db import ProofMeshDB


def versions(db):
    with db.transaction(write=False) as conn:
        return migrations.applied_versions(conn)


def columns(conn, table):
    return [row[0] for row in conn.execute(
        "SELECT column_name FROM information_schema.columns "
        "WHERE table_schema=current_schema() AND table_name=%s ORDER BY ordinal_position", (table,))]


def exists(conn, table):
    return conn.execute("SELECT to_regclass(%s)", (table,)).fetchone()[0] is not None


def test_bootstrap_records_the_baseline_and_restarts_cleanly(tmp_path):
    path = tmp_path / "board.db"
    with closing(ProofMeshDB(path)):
        pass
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            rows = [tuple(row) for row in conn.execute(
                f"SELECT version,name FROM {migrations.MIGRATION_TABLE} ORDER BY version")]
            assert rows == [(migrations.BASELINE_VERSION, migrations.BASELINE_NAME)]
            assert migrations.current_version(conn) == migrations.BASELINE_VERSION


def test_recorded_migrations_are_not_replayed(tmp_path, monkeypatch):
    path = tmp_path / "board.db"
    runs = []
    migration = migrations.Migration(
        1, "probe-table",
        sql="CREATE TABLE IF NOT EXISTS pm_probe(a INTEGER)",
        apply=lambda conn: runs.append("applied"))
    monkeypatch.setattr(migrations, "MIGRATIONS", (migration,))
    for attempt in (1, 2):
        with closing(ProofMeshDB(path)) as db:
            assert versions(db) == (0, 1), f"attempt {attempt}"
    assert runs == ["applied"]  # the counter proves the migration ran once


def test_legacy_schema_adopts_ordered_migrations(tmp_path, monkeypatch):
    """A database that predates the framework keeps its data and gains the changes."""
    from pg_test_helpers import open_test_pg

    path = tmp_path / "legacy.db"
    with open_test_pg(path) as conn:
        conn.execute("CREATE TABLE pm_legacy_probe(a INTEGER)")
        conn.execute("INSERT INTO pm_legacy_probe(a) VALUES(1)")
    add_column = migrations.Migration(
        1, "add-column",
        sql="ALTER TABLE IF EXISTS pm_legacy_probe ADD COLUMN IF NOT EXISTS b INTEGER")
    backfill = migrations.Migration(
        2, "backfill-column",
        apply=lambda conn: conn.execute("UPDATE pm_legacy_probe SET b=42"))
    monkeypatch.setattr(migrations, "MIGRATIONS", (add_column, backfill))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert "b" in columns(conn, "pm_legacy_probe")
            row = conn.execute("SELECT a,b FROM pm_legacy_probe").fetchone()
            assert tuple(row) == (1, 42)
            assert migrations.applied_versions(conn) == (0, 1, 2)


def test_drop_column_shrinks_an_existing_table(tmp_path, monkeypatch):
    from pg_test_helpers import open_test_pg

    path = tmp_path / "legacy.db"
    with open_test_pg(path) as conn:
        conn.execute("CREATE TABLE pm_legacy_probe(a INTEGER, b INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "drop-column",
                            sql="ALTER TABLE IF EXISTS pm_legacy_probe DROP COLUMN IF EXISTS b"),))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert columns(conn, "pm_legacy_probe") == ["a"]


def test_drop_migrations_are_re_runnable_on_a_fresh_schema(tmp_path, monkeypatch):
    """The same defensive DDL must also survive a schema that never had the objects."""
    from pg_test_helpers import open_test_pg

    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "drop-table", sql="DROP TABLE IF EXISTS pm_legacy_probe"),
        migrations.Migration(2, "drop-column",
                             sql="ALTER TABLE IF EXISTS pm_legacy_probe DROP COLUMN IF EXISTS a"),))
    legacy = tmp_path / "legacy.db"
    with open_test_pg(legacy) as conn:
        conn.execute("CREATE TABLE pm_legacy_probe(a INTEGER)")
    for path in (legacy, tmp_path / "fresh.db"):
        with closing(ProofMeshDB(path)) as db:
            with db.transaction(write=False) as conn:
                assert not exists(conn, "pm_legacy_probe")
                assert migrations.applied_versions(conn) == (0, 1, 2)


def test_failed_migration_is_not_recorded_and_rolls_back(tmp_path, monkeypatch):
    path = tmp_path / "boom.db"

    def explode(conn):
        conn.execute("CREATE TABLE pm_half_applied(a INTEGER)")
        raise RuntimeError("migration exploded")

    monkeypatch.setattr(migrations, "MIGRATIONS", (migrations.Migration(1, "boom", apply=explode),))
    with pytest.raises(RuntimeError, match="migration exploded"):
        with closing(ProofMeshDB(path)):
            pass

    # The rolled-back attempt left no half-applied DDL and no version table at all
    # (the whole bootstrap transaction rolled back, including the baseline row).
    from pg_test_helpers import open_test_pg
    with open_test_pg(path) as conn:
        assert not exists(conn, "pm_half_applied")
        assert not exists(conn, migrations.MIGRATION_TABLE)

    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert migrations.applied_versions(conn) == (0,)

    # Retrying after fixing the migration records it exactly once.
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "boom-fixed", sql="CREATE TABLE IF NOT EXISTS pm_half_applied(a INTEGER)"),))
    with closing(ProofMeshDB(path)) as db:
        assert versions(db) == (0, 1)


def test_previous_release_database_gains_the_new_migration(tmp_path, monkeypatch):
    """The real upgrade path: a tracked database from the previous release."""
    path = tmp_path / "board.db"
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(path)) as db:
        assert versions(db) == (0,)
    # Next release adds an ordered migration; restarting the Host applies it once.
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "add-probe", sql="CREATE TABLE IF NOT EXISTS pm_next_release(a INTEGER)"),))
    for attempt in (1, 2):
        with closing(ProofMeshDB(path)) as db:
            with db.transaction(write=False) as conn:
                assert exists(conn, "pm_next_release"), f"attempt {attempt}"
                assert migrations.applied_versions(conn) == (0, 1)


def test_pre_framework_database_adopts_the_baseline_and_pending(tmp_path, monkeypatch):
    """A database created before this framework has no version table at all."""
    from pg_test_helpers import open_test_pg

    path = tmp_path / "pre-framework.db"
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(path)):
        pass
    with open_test_pg(path) as conn:
        # Simulate the shape of a database that predates the migration framework.
        conn.execute(f"DROP TABLE {migrations.MIGRATION_TABLE}")
        conn.execute("CREATE TABLE pm_pre_framework_probe(a INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "probe-column",
                            sql="ALTER TABLE IF EXISTS pm_pre_framework_probe ADD COLUMN IF NOT EXISTS b INTEGER"),))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert "b" in columns(conn, "pm_pre_framework_probe")
            # Baseline plus every migration, because nothing was tracked before.
            assert migrations.applied_versions(conn) == (0, 1)


def test_migrations_apply_in_version_order(tmp_path, monkeypatch):
    path = tmp_path / "ordered.db"

    def record(conn, value):
        conn.execute("INSERT INTO pm_order_probe(value) VALUES(%s)", (value,))

    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "create", sql="CREATE TABLE IF NOT EXISTS pm_order_probe(value INTEGER)"),
        migrations.Migration(2, "first-row", apply=lambda conn: record(conn, 1)),
        migrations.Migration(3, "second-row", sql="INSERT INTO pm_order_probe(value) VALUES(2)"),))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            rows = [row[0] for row in conn.execute("SELECT value FROM pm_order_probe ORDER BY value")]
            assert rows == [1, 2]
            assert migrations.applied_versions(conn) == (0, 1, 2, 3)


def test_read_only_open_never_migrates(tmp_path, monkeypatch):
    path = tmp_path / "board.db"
    with closing(ProofMeshDB(path)):
        pass
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "late-table", sql="CREATE TABLE IF NOT EXISTS pm_late(a INTEGER)"),))
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert migrations.applied_versions(conn) == (0,)
            assert not exists(conn, "pm_late")


def test_migrations_live_in_the_isolated_test_schema(tmp_path):
    """pg_test_helpers maps each test database path to its own PostgreSQL schema."""
    with closing(ProofMeshDB(tmp_path / "first.db")) as db:
        with db.transaction(write=False) as conn:
            first_schema = conn.execute("SELECT current_schema()").fetchone()[0]
            assert first_schema.startswith("pmt_")
            assert exists(conn, migrations.MIGRATION_TABLE)
    with closing(ProofMeshDB(tmp_path / "second.db")) as db:
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT current_schema()").fetchone()[0] != first_schema
            assert migrations.applied_versions(conn) == (0,)


@pytest.mark.parametrize("bad", [
    (migrations.Migration(2, "later", sql="SELECT 1"), migrations.Migration(1, "earlier", sql="SELECT 1")),
    (migrations.Migration(1, "one", sql="SELECT 1"), migrations.Migration(1, "again", sql="SELECT 1")),
])
def test_validation_rejects_malformed_lists(bad):
    with pytest.raises((TypeError, ValueError)):
        migrations.validate_migrations(bad)


def test_validation_rejects_empty_and_duplicate_definitions():
    with pytest.raises(ValueError):
        migrations.validate_migrations((migrations.Migration(1, "noop"),))
    with pytest.raises(ValueError):
        migrations.validate_migrations((migrations.Migration(1, "  ", sql="SELECT 1"),))
    with pytest.raises(TypeError):
        migrations.validate_migrations((migrations.Migration(True, "bool", sql="SELECT 1"),))
    with pytest.raises(ValueError):
        migrations.validate_migrations((migrations.Migration(0, "zero", sql="SELECT 1"),))
