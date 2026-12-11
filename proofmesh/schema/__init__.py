"""Ordered table and index DDL for the PostgreSQL bootstrap."""

from . import collaboration, exploration, identity, metadata, tasks, verification

# Register each subsystem here in dependency order. In each subsystem, keep
# a table's indexes in its DDL block and order foreign keys after their targets.
DDL_GROUPS = (
    metadata.DDL,
    identity.DDL,
    tasks.DDL,
    exploration.DDL,
    collaboration.DDL,
    verification.DDL,
)
SCHEMA = "".join(block for group in DDL_GROUPS for block in group)
