"""Minimal ProofMesh Python CLI for verifier workers, PG schema bootstrap, and Goldbach sync."""

from __future__ import annotations

import argparse
from contextlib import closing
import os
import sys

from . import __version__
from .goldbach_runtime import atomic_write, request_json

__all__ = ["atomic_write", "main", "request_json"]


def _db_init(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="proofmesh db-init", description="Bootstrap or migrate the PostgreSQL schema.")
    parser.add_argument(
        "--database-url",
        "--db",
        dest="db",
        default=os.getenv("PROOFMESH_DATABASE_URL") or os.getenv("DATABASE_URL"),
        help="PostgreSQL connection DSN (defaults to PROOFMESH_DATABASE_URL)",
    )
    parser.add_argument("--schema", default=None, help="Optional PostgreSQL schema name")
    args = parser.parse_args(argv)
    from .db import ProofMeshDB

    with closing(ProofMeshDB(args.db, schema=args.schema)):
        pass
    print("OK")
    return 0


def main(argv=None):
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    args_list = list(sys.argv[1:] if argv is None else argv)
    if args_list and args_list[0] == "verifier-worker":
        from . import worker
        return worker.main(args_list[1:])
    if args_list and args_list[0] == "goldbach-gateway":
        from .goldbach_gateway import main as gateway_main
        return gateway_main(args_list[1:])
    if args_list and args_list[0] == "goldbach-sync":
        from .goldbach_sync import main as sync_main
        return sync_main(args_list[1:])
    if args_list and args_list[0] == "import-gap":
        from . import import_gap
        return import_gap.main(args_list[1:])
    if args_list and args_list[0] == "db-init":
        return _db_init(args_list[1:])

    parser = argparse.ArgumentParser(prog="proofmesh", description=__doc__)
    parser.add_argument("--version", action="version", version=f"proofmesh {__version__}")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("verifier-worker", help="run an outbound verifier worker")
    commands.add_parser("goldbach-gateway", help="sync the public catalogue or run the private submission gateway")
    commands.add_parser("goldbach-sync", help="synchronize Goldbach focus tasks and priority status")
    commands.add_parser("import-gap", help="import a Goldbach lease")
    commands.add_parser("db-init", help="bootstrap or migrate the canonical PostgreSQL 16 schema")
    parser.parse_args(args_list)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
