"""Ordered schema migrations: recording, idempotency and upgrade paths."""

from contextlib import closing
import os
import subprocess
import sys

import psycopg
import pytest

from proofmesh import cli, migrations
from proofmesh.db import ProofMeshDB
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier


#: Versions this build records for a fresh database: the baseline plus every
#: migration in :data:`migrations.MIGRATIONS`.  Tests that inject a temporary
#: migration have to stay above the highest real version, or the checksum guard
#: would treat the injected definition as a rewritten released migration.
RECORDED = (migrations.BASELINE_VERSION, *(migration.version for migration in migrations.MIGRATIONS))
NEXT_VERSION = RECORDED[-1] + 1


def versions(db):
    with db.transaction(write=False) as conn:
        return migrations.applied_versions(conn)


def columns(conn, table):
    return [row[0] for row in conn.execute(
        "SELECT column_name FROM information_schema.columns "
        "WHERE table_schema=current_schema() AND table_name=%s ORDER BY ordinal_position", (table,))]


def exists(conn, table):
    """Look the object up in this schema only: a sibling schema must not satisfy it.

    An unqualified ``to_regclass('github_requests')`` resolves through ``search_path``
    and therefore finds ``public.github_requests`` while this schema has no such
    table at all, which silently turns absence assertions into no-ops.
    """
    return conn.execute(
        "SELECT to_regclass(current_schema() || '.' || %s)", (table,)).fetchone()[0] is not None


#: Objects owned by the migration bookkeeping itself, excluded from catalog guards.
_BOOKKEEPING = (migrations.MIGRATION_TABLE,)


def catalog(conn):
    """Snapshot one schema's structure, normalised so two schemas compare equal."""
    schema = conn.execute("SELECT current_schema()").fetchone()[0]

    def clean(value):
        return value.replace(schema, "$schema") if isinstance(value, str) else value

    def keep(name):
        return name not in _BOOKKEEPING

    def rows(sql):
        return [
            tuple(clean(value) if isinstance(value, str) else value for value in row)
            for row in conn.execute(sql).fetchall()]

    return {
        "relations": {row for row in rows(
            "SELECT c.relname, c.relkind FROM pg_class c "
            "JOIN pg_namespace n ON n.oid = c.relnamespace "
            "WHERE n.nspname = current_schema() AND c.relkind IN ('r','p','S','v','m')") if keep(row[0])},
        "columns": {row for row in rows(
            "SELECT table_name, column_name, data_type, is_nullable, column_default "
            "FROM information_schema.columns WHERE table_schema = current_schema()") if keep(row[0])},
        # pg_constraint, not information_schema: the latter synthesises OID-named
        # NOT NULL constraints that differ between two schemas of the same shape.
        "constraints": {row for row in rows(
            "SELECT r.relname, k.conname, k.contype, pg_get_constraintdef(k.oid) "
            "FROM pg_constraint k JOIN pg_class r ON r.oid = k.conrelid "
            "JOIN pg_namespace n ON n.oid = r.relnamespace "
            "WHERE n.nspname = current_schema() AND k.contype IN ('p','u','f','c','x')")
            if keep(row[0])},
        "indexes": {row for row in rows(
            "SELECT tablename, indexname, indexdef FROM pg_indexes "
            "WHERE schemaname = current_schema()") if keep(row[0])},
        "triggers": {row for row in rows(
            "SELECT c.relname, t.tgname, pg_get_triggerdef(t.oid) FROM pg_trigger t "
            "JOIN pg_class c ON c.oid = t.tgrelid "
            "JOIN pg_namespace n ON n.oid = c.relnamespace "
            "WHERE n.nspname = current_schema() AND NOT t.tgisinternal") if keep(row[0])},
        "functions": {row for row in rows(
            "SELECT p.proname, pg_get_function_identity_arguments(p.oid) FROM pg_proc p "
            "JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = current_schema()")},
    }


def catalog_of(db):
    with db.transaction(write=False) as conn:
        return catalog(conn)


def catalog_difference(first, second):
    """Return the entries two catalogs disagree on, as readable strings per kind."""
    return {kind: sorted(map(repr, first[kind] ^ second[kind]))
            for kind in first if first[kind] != second[kind]}


def test_bootstrap_records_the_baseline_and_restarts_cleanly(tmp_path):
    path = tmp_path / "board.db"
    with closing(ProofMeshDB(path)):
        pass
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            rows = [tuple(row) for row in conn.execute(
                f"SELECT version,name FROM {migrations.MIGRATION_TABLE} ORDER BY version")]
            expected_rows = [
                (migrations.BASELINE_VERSION, migrations.BASELINE_NAME),
                *((m.version, m.name) for m in migrations.MIGRATIONS),
            ]
            assert rows == expected_rows
            assert migrations.current_version(conn) == expected_rows[-1][0]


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
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(path)):
        pass
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(NEXT_VERSION, "late-table", sql="CREATE TABLE IF NOT EXISTS pm_late(a INTEGER)"),))
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert migrations.applied_versions(conn) == (migrations.BASELINE_VERSION,)
            assert not exists(conn, "pm_late")


def test_migrations_live_in_the_isolated_test_schema(tmp_path):
    """pg_test_helpers maps each test database path to its own PostgreSQL schema."""
    expected = (migrations.BASELINE_VERSION, *(m.version for m in migrations.MIGRATIONS))
    with closing(ProofMeshDB(tmp_path / "first.db")) as db:
        with db.transaction(write=False) as conn:
            first_schema = conn.execute("SELECT current_schema()").fetchone()[0]
            assert first_schema.startswith("pmt_")
            assert exists(conn, migrations.MIGRATION_TABLE)
    with closing(ProofMeshDB(tmp_path / "second.db")) as db:
        with db.transaction(write=False) as conn:
            assert conn.execute("SELECT current_schema()").fetchone()[0] != first_schema
            assert migrations.applied_versions(conn) == expected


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
    with pytest.raises(TypeError):
        migrations.validate_migrations((migrations.Migration(1, "none", sql=None),))


# --- read-only CLI paths never migrate -------------------------------------

VICTIM = "pm_readonly_cli_victim"


def board_with_victim(path):
    """A migrated board plus a probe table that a pending migration would drop."""
    from pg_test_helpers import open_test_pg

    with open_test_pg(path) as conn:
        conn.execute(f"CREATE TABLE {VICTIM}(a INTEGER)")
    with closing(ProofMeshDB(path)) as db:
        ProofMeshService(db, Verifier("mock")).create_task(
            "Conjectures.Demo.ReadOnly", "True", task_id="probe")


READ_ONLY_CALLS = (
    ("status", lambda db: ["status", *db, "--json"]),
    ("status-task", lambda db: ["status", "probe", *db, "--json"]),
    ("leaderboard", lambda db: ["leaderboard", *db, "--json"]),
    ("credits", lambda db: ["credits", "probe", *db, "--json"]),
    ("verifiers", lambda db: ["verifiers", *db, "--json"]),
    ("dispatch-queue", lambda db: ["dispatch-queue", *db, "--json"]),
    ("live", lambda db: ["live", *db, "--json"]),
    ("proposals-list", lambda db: ["proposals", "list", "--task-id", "probe", *db, "--json"]),
    ("notes-list", lambda db: ["notes", "list", "--task-id", "probe", *db, "--json"]),
    ("invite-list", lambda db: ["invite", "list", *db, "--json"]),
    ("tokens-list", lambda db: ["tokens", "list", *db, "--json"]),
    ("maintenance-status", lambda db: ["maintenance", "status", *db]),
)


@pytest.mark.parametrize(("name", "build"), READ_ONLY_CALLS, ids=[c[0] for c in READ_ONLY_CALLS])
def test_read_only_commands_never_apply_pending_migrations(tmp_path, monkeypatch, capsys, name, build):
    """A read-only reporting command must not run a pending DROP TABLE migration."""
    path = tmp_path / f"{name}.db"
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    board_with_victim(path)
    db_arg = ["--db", str(path)]
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(NEXT_VERSION, "drop-victim", sql=f"DROP TABLE {VICTIM}"),))
    assert cli.main(build(db_arg)) == 0
    capsys.readouterr()
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert exists(conn, VICTIM), "a read-only command applied a destructive migration"
            # The board was bootstrapped with an empty migration list, so only the
            # baseline is recorded and the injected pending migration must not run.
            assert migrations.applied_versions(conn) == (migrations.BASELINE_VERSION,)


def test_export_merged_does_not_migrate_and_the_write_path_still_does(tmp_path, monkeypatch, capsys):
    path = tmp_path / "board.db"
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    board_with_victim(path)
    db_arg = ["--db", str(path)]
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(NEXT_VERSION, "drop-victim", sql=f"DROP TABLE {VICTIM}"),))
    # export-merged reads the board and only refuses because nothing is merged yet,
    # which proves it reached the database instead of failing on a write attempt.
    assert cli.main(["export-merged", "probe", *db_arg]) == 1
    assert "no merged proof" in capsys.readouterr().err
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert exists(conn, VICTIM)
            assert migrations.applied_versions(conn) == (migrations.BASELINE_VERSION,)
    # A command that writes the board migrates as before.
    assert cli.main(["maintenance", "off", *db_arg]) == 0
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert not exists(conn, VICTIM)
            # Bootstrapped with an empty list, so the write path applies exactly the
            # one migration this test injected.
            assert migrations.applied_versions(conn) == (migrations.BASELINE_VERSION, NEXT_VERSION)


def test_exists_ignores_a_same_named_table_in_a_visible_sibling_schema(tmp_path):
    """Regression for the unqualified to_regclass lookup that hid leakage."""
    from pg_test_helpers import open_test_pg

    target = tmp_path / "target.db"
    with closing(ProofMeshDB(target)):
        pass
    with open_test_pg(tmp_path / "decoy.db") as conn:
        conn.execute("CREATE TABLE pm_decoy(a INTEGER)")
        decoy_schema = conn.execute("SELECT current_schema()").fetchone()[0]
    with closing(ProofMeshDB(target, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            schema = conn.execute("SELECT current_schema()").fetchone()[0]
            # search_path reaches the sibling schema, so an unqualified lookup finds it
            conn.execute(f'SET LOCAL search_path TO "{schema}", "{decoy_schema}"')
            assert conn.execute("SELECT to_regclass('pm_decoy')").fetchone()[0] is not None
            # the schema-qualified helper does not
            assert not exists(conn, "pm_decoy")


# --- applied migrations are immutable --------------------------------------


def test_renaming_an_applied_migration_fails_the_start(tmp_path, monkeypatch):
    path = tmp_path / "renamed.db"
    original = migrations.Migration(
        1, "create-probe", sql="CREATE TABLE IF NOT EXISTS pm_rename_drift(a INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (original,))
    with closing(ProofMeshDB(path)):
        pass
    monkeypatch.setattr(migrations, "MIGRATIONS", (
        migrations.Migration(1, "renamed-probe",
                             sql="CREATE TABLE IF NOT EXISTS pm_rename_drift(a INTEGER)"),))
    with pytest.raises(migrations.MigrationDriftError) as failed:
        with closing(ProofMeshDB(path)):
            pass
    message = str(failed.value)
    assert "version 1" in message
    assert "create-probe" in message and "renamed-probe" in message
    assert original.checksum() in message
    assert "must never be edited or renamed" in message
    # The refusal changed nothing: the recorded definition is still the original.
    with closing(ProofMeshDB(path, read_only=True)) as db:
        with db.transaction(write=False) as conn:
            assert migrations.recorded_migrations(conn)[1] == ("create-probe", original.checksum())


def test_editing_an_applied_migration_sql_fails_the_start(tmp_path, monkeypatch):
    path = tmp_path / "edited.db"
    first = migrations.Migration(1, "add-column",
                                sql="ALTER TABLE IF EXISTS tasks ADD COLUMN IF NOT EXISTS legacy_x INTEGER")
    monkeypatch.setattr(migrations, "MIGRATIONS", (first,))
    with closing(ProofMeshDB(path)):
        pass
    unchanged_name = migrations.Migration(
        1, "add-column", sql="ALTER TABLE IF EXISTS tasks ADD COLUMN IF NOT EXISTS legacy_y INTEGER")
    monkeypatch.setattr(migrations, "MIGRATIONS", (unchanged_name,))
    with pytest.raises(migrations.MigrationDriftError) as failed:
        with closing(ProofMeshDB(path)):
            pass
    assert first.checksum() in str(failed.value)
    assert unchanged_name.checksum() in str(failed.value)


def test_appending_a_new_version_records_each_checksum(tmp_path, monkeypatch):
    path = tmp_path / "append.db"
    first = migrations.Migration(1, "one", sql="CREATE TABLE IF NOT EXISTS pm_ck_one(a INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (first,))
    with closing(ProofMeshDB(path)):
        pass
    second = migrations.Migration(2, "two", sql="CREATE TABLE IF NOT EXISTS pm_ck_two(a INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (first, second))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert exists(conn, "pm_ck_two")
            assert migrations.recorded_migrations(conn) == {
                0: (migrations.BASELINE_NAME, ""),
                1: ("one", first.checksum()),
                2: ("two", second.checksum()),
            }
    # A third start is a clean no-op.
    with closing(ProofMeshDB(path)) as db:
        assert versions(db) == (0, 1, 2)


def test_a_recorded_version_without_a_checksum_starts_and_is_upgraded(tmp_path, monkeypatch):
    """Rows written before checksum tracking are unknown, not drift."""
    from pg_test_helpers import open_test_pg

    path = tmp_path / "legacy-row.db"
    runs = []
    migration = migrations.Migration(
        1, "probe", sql="CREATE TABLE IF NOT EXISTS pm_legacy_row(a INTEGER)",
        apply=lambda conn: runs.append(1))
    monkeypatch.setattr(migrations, "MIGRATIONS", (migration,))
    with closing(ProofMeshDB(path)):
        pass
    with open_test_pg(path) as conn:
        conn.execute(f"UPDATE {migrations.MIGRATION_TABLE} SET checksum='' WHERE version=1")
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert migrations.recorded_migrations(conn)[1] == ("probe", migration.checksum())
    assert runs == [1]  # upgraded in place, never re-run


def test_a_version_table_created_before_checksums_gains_the_column(tmp_path, monkeypatch):
    from pg_test_helpers import open_test_pg

    path = tmp_path / "old-table.db"
    with open_test_pg(path) as conn:
        conn.execute(f"""CREATE TABLE {migrations.MIGRATION_TABLE} (
            version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at DOUBLE PRECISION NOT NULL)""")
        conn.execute(f"INSERT INTO {migrations.MIGRATION_TABLE} VALUES(0,'base-ddl',0)")
    added = migrations.Migration(
        1, "after-upgrade", sql="CREATE TABLE IF NOT EXISTS pm_after_upgrade(a INTEGER)")
    monkeypatch.setattr(migrations, "MIGRATIONS", (added,))
    with closing(ProofMeshDB(path)) as db:
        with db.transaction(write=False) as conn:
            assert "checksum" in columns(conn, migrations.MIGRATION_TABLE)
            assert exists(conn, "pm_after_upgrade")
            assert migrations.recorded_migrations(conn)[1] == ("after-upgrade", added.checksum())


# --- a fresh schema must not change when migrations replay ------------------

RESURRECTED_DDL = "CREATE TABLE IF NOT EXISTS pm_resurrected(a INTEGER);"


def test_migrations_are_a_noop_on_a_fresh_schema(tmp_path, monkeypatch):
    """The base DDL is the current shape: replaying migrations adds and drops nothing.

    A migration that is not a no-op here is one the next start can undo, because the
    base DDL rebuilds what it dropped while the recorded version keeps it from
    running again.
    """
    real = migrations.MIGRATIONS
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(tmp_path / "unmigrated.db")) as db:
        unmigrated = catalog_of(db)
    monkeypatch.setattr(migrations, "MIGRATIONS", real)
    with closing(ProofMeshDB(tmp_path / "migrated.db")) as db:
        replay = catalog_of(db)
    assert catalog_difference(replay, unmigrated) == {}


def test_the_noop_guard_catches_a_migration_the_base_ddl_undoes(tmp_path, monkeypatch):
    """Counter-example: the guard goes red when the base DDL resurrects a dropped table."""
    from proofmesh import db as db_module

    monkeypatch.setattr(db_module, "SCHEMA", db_module.SCHEMA + RESURRECTED_DDL)
    drop = migrations.Migration(1, "drop-pm-resurrected", sql="DROP TABLE IF EXISTS pm_resurrected")
    monkeypatch.setattr(migrations, "MIGRATIONS", (drop,))
    migrated = tmp_path / "resurrected.db"
    with closing(ProofMeshDB(migrated)) as db:
        first_start = catalog_of(db)
        with db.transaction(write=False) as conn:
            assert not exists(conn, "pm_resurrected")
    monkeypatch.setattr(migrations, "MIGRATIONS", ())
    with closing(ProofMeshDB(tmp_path / "plain.db")) as db:
        unmigrated = catalog_of(db)
        with db.transaction(write=False) as conn:
            assert exists(conn, "pm_resurrected")
    difference = catalog_difference(first_start, unmigrated)
    assert "pm_resurrected" in "\n".join(difference["relations"])
    # And the second start really does bring the dropped table back.
    monkeypatch.setattr(migrations, "MIGRATIONS", (drop,))
    with closing(ProofMeshDB(migrated)) as db:
        with db.transaction(write=False) as conn:
            assert exists(conn, "pm_resurrected")
            assert migrations.applied_versions(conn) == (0, 1)


# --- failure and concurrency semantics -------------------------------------


def test_a_failing_sql_statement_rolls_back_the_whole_bootstrap(tmp_path, monkeypatch):
    path = tmp_path / "sql-failure.db"
    monkeypatch.setattr(migrations, "MIGRATIONS", (migrations.Migration(
        1, "half-sql",
        sql="CREATE TABLE pm_half_sql(a INTEGER); SELECT * FROM pm_absent_relation;"),))
    with pytest.raises(psycopg.errors.UndefinedTable):
        with closing(ProofMeshDB(path)):
            pass
    from pg_test_helpers import open_test_pg
    with open_test_pg(path) as conn:
        assert not exists(conn, "pm_half_sql")
        # The baseline row rolled back with the rest of the bootstrap transaction.
        assert not exists(conn, migrations.MIGRATION_TABLE)
    # Fixing the migration lets the same database start and record it once.
    monkeypatch.setattr(migrations, "MIGRATIONS", (migrations.Migration(
        1, "half-sql-fixed", sql="CREATE TABLE IF NOT EXISTS pm_half_sql(a INTEGER)"),))
    with closing(ProofMeshDB(path)) as db:
        assert versions(db) == (0, 1)


CONCURRENT_CHILD = """
import sys

from proofmesh import migrations
from proofmesh.db import ProofMeshDB


def slow(conn):
    conn.execute("INSERT INTO pm_concurrent_runs(n) VALUES(1)")
    conn.execute("SELECT pg_sleep(0.4)")


migrations.MIGRATIONS = (
    migrations.Migration(1, "concurrent-create",
                         sql="CREATE TABLE IF NOT EXISTS pm_concurrent_runs(n INTEGER)",
                         apply=slow),
)
db = ProofMeshDB(schema=sys.argv[1])
db.close()
"""


def test_two_processes_starting_together_record_a_migration_once(tmp_path):
    """The schema advisory lock serializes rivals: the body runs once, nobody fails."""
    from pg_test_helpers import open_test_pg, schema_for_path, test_database_url

    path = tmp_path / "concurrent.db"
    schema = schema_for_path(path)
    with open_test_pg(path):
        pass  # both children must find the same schema
    env = {**os.environ, "PROOFMESH_DATABASE_URL": test_database_url(),
           "PROOFMESH_DB_SCHEMA": schema}
    children = [subprocess.Popen([sys.executable, "-c", CONCURRENT_CHILD, schema], env=env,
                                 cwd=os.getcwd(), stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 text=True) for _ in range(2)]
    for child in children:
        stdout, stderr = child.communicate(timeout=60)
        assert child.returncode == 0, stderr
        assert stdout == "" and stderr == ""
    with open_test_pg(path) as conn:
        rows = [tuple(row) for row in conn.execute(
            f"SELECT version,name FROM {migrations.MIGRATION_TABLE} ORDER BY version")]
        assert rows == [(0, "base-ddl"), (1, "concurrent-create")]
        assert conn.execute("SELECT count(*) FROM pm_concurrent_runs").fetchone()[0] == 1



def test_published_migrations_are_immutable():
    """Pin what has been released: rewriting an applied migration breaks every
    upgraded database at startup (``MigrationDriftError``), and CI cannot see it
    because a fresh schema only ever runs the current definitions once."""
    pinned = {
        (1, "verifier-hot-partial-indexes"):
            "6ea1edd503333d8e8599af50e66f702c3c440377dc35ebd5927cc356e2f2c9d1",
        (2, "verifier-admission-tiers"):
            "aaa7d883203e7eedccb98d3a3177defa535d5532aec86a8a3a3967aeed38467c",
        (3, "verifier-admission-challenges"):
            "d3196203fb87b9825133d7c4f0b1a434a80b2fe84400778f13df78bd418959d8",
        (4, "runtime-settings"):
            "a459d6d7cd83eaf5cc2a8d9a4ccb9ba4c7926925f94276d1bd3b129da8206cad",
        (5, "exploration-attribution"):
            "aeaba6676f2f246a09ffd077d248e82a6f972f30dde34e975385d2bca45b8322",
    }
    actual = {(migration.version, migration.name): migration.checksum()
              for migration in migrations.MIGRATIONS}
    assert actual == pinned, (
        "已发布的迁移不可改写或改名：任何已升级的库会在下次启动时抛 MigrationDriftError。"
        "需要变更请追加一条更高版本的迁移，而不是修改这一条。")


def test_legacy_admission_schema_converges_to_a_fresh_one(tmp_path):
    """An old ``shared/advanced`` + ``image`` table must end up shaped like a new one."""
    import secrets
    from pg_test_helpers import test_database_url

    dsn = test_database_url()
    legacy = "legacy_" + secrets.token_hex(6)
    fresh = "fresh_" + secrets.token_hex(6)
    with psycopg.connect(dsn) as conn:
        conn.execute(f'CREATE SCHEMA "{legacy}"')
        conn.execute(f'CREATE SCHEMA "{fresh}"')
        conn.execute(f'SET search_path TO "{legacy}"')
        conn.execute(
            """CREATE TABLE verifier_admissions (
                   token_hash TEXT PRIMARY KEY, member_id TEXT NOT NULL, worker_id TEXT NOT NULL,
                   tier TEXT NOT NULL CHECK (tier IN ('shared','advanced')),
                   baseline_id TEXT NOT NULL, image TEXT NOT NULL,
                   expires_at DOUBLE PRECISION NOT NULL)""")
        conn.execute("""INSERT INTO verifier_admissions VALUES
                        ('h1','m','w','shared','b','registry:tag',1),
                        ('h2','m','w','advanced','b','registry:tag',2)""")
    try:
        with closing(ProofMeshDB(dsn, schema=legacy)) as upgraded, \
                closing(ProofMeshDB(dsn, schema=fresh)) as reference:
            with upgraded.transaction(write=False) as conn:
                tiers = [row[0] for row in conn.execute(
                    "SELECT tier FROM verifier_admissions ORDER BY token_hash")]
                assert tiers == ["basic", "heavy"]
                assert "image" not in columns(conn, "verifier_admissions")
            assert catalog_difference(catalog_of(reference), catalog_of(upgraded)) == {}
    finally:
        with psycopg.connect(dsn) as conn:
            for schema in (legacy, fresh):
                conn.execute(f'DROP SCHEMA IF EXISTS "{schema}" CASCADE')


def test_runtime_settings_and_attribution_upgrade_can_be_replayed(tmp_path):
    with closing(ProofMeshDB(tmp_path / "upgrade.db")) as db, db.transaction() as conn:
        conn.execute("DROP TABLE runtime_settings")
        conn.execute("ALTER TABLE exploration_events DROP COLUMN model_id, DROP COLUMN harness")
        conn.execute("DROP INDEX exploration_claim_attribution")
        conn.execute("DELETE FROM schema_migrations WHERE version > 3")
        pending = migrations.apply_pending(conn)
        assert [entry.version for entry in pending] == [4, 5]
        conn.execute("INSERT INTO runtime_settings VALUES('policy','{}',3)")
        for entry in pending:
            entry.run(conn)
        assert conn.execute("SELECT version FROM runtime_settings WHERE name='policy'").fetchone()[0] == 3
        assert {"model_id", "harness"} <= set(columns(conn, "exploration_events"))
        assert exists(conn, "exploration_claim_attribution")
