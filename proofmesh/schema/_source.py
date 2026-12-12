"""Read the same ordered PostgreSQL sources embedded by pm-data."""

from functools import cache
from importlib.resources import files
from itertools import groupby
import json

_SQL = files(__package__).joinpath("sql")
MANIFEST = json.loads(_SQL.joinpath("manifest.json").read_bytes())


@cache
def read_sql(path: str) -> str:
    return _SQL.joinpath(path).read_bytes().decode("utf-8")


@cache
def base_schema_sql() -> str:
    return "".join(read_sql(path) for path in MANIFEST["base_schema"])


@cache
def ddl_group(name: str) -> tuple[str, ...]:
    """Keep table and index fragments together in the legacy DDL tuple."""
    paths = (path for path in MANIFEST["base_schema"] if path.startswith(f"base/{name}/"))
    return tuple(
        "".join(read_sql(path) for path in fragments)
        for _, fragments in groupby(paths, key=lambda path: path.split(".", 1)[0])
    )
