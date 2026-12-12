"""Legacy ordered table and index DDL views of the PostgreSQL manifest."""

from . import collaboration, exploration, identity, metadata, tasks, verification
from ._source import MANIFEST, ddl_group

# Each base/<subsystem>/ directory supplies one group in manifest order.
_subsystems = dict.fromkeys(
    path.split("/")[1]
    for path in MANIFEST["base_schema"]
    if path.startswith("base/") and path.count("/") == 2
)
DDL_GROUPS = tuple(ddl_group(name) for name in _subsystems)
SCHEMA = "".join(block for group in DDL_GROUPS for block in group)
