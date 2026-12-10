"""Bootstrap bookkeeping for ordered schema migrations."""

#: Table that records which ordered migrations a schema has adopted.
MIGRATION_TABLE = "schema_migrations"

DDL = (
    f"""CREATE TABLE IF NOT EXISTS {MIGRATION_TABLE} (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at DOUBLE PRECISION NOT NULL,
    checksum TEXT NOT NULL DEFAULT ''
);
""",
)
