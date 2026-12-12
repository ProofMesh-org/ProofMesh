"""Bootstrap bookkeeping for ordered schema migrations."""

from ._source import ddl_group, read_sql

MIGRATION_TABLE = "schema_migrations"
SETTINGS_SQL = read_sql("base/metadata/02-runtime_settings.sql")
DDL = ddl_group("metadata")
