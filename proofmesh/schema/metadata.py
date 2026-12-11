"""Bootstrap bookkeeping for ordered schema migrations."""

#: Table that records which ordered migrations a schema has adopted.
MIGRATION_TABLE = "schema_migrations"

SETTINGS_SQL = """CREATE TABLE IF NOT EXISTS runtime_settings (
    name TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    version BIGINT NOT NULL CHECK (version > 0)
);
"""

DDL = (
    f"""CREATE TABLE IF NOT EXISTS {MIGRATION_TABLE} (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at DOUBLE PRECISION NOT NULL,
    checksum TEXT NOT NULL DEFAULT ''
);
""",
    SETTINGS_SQL,
)
