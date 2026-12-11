"""Minimal pytest fixtures for the retained ProofMesh core checks."""

from __future__ import annotations

from contextlib import closing
import os

import pytest


@pytest.fixture
def pg_db():
    """Provide a ProofMeshDB backed by a throwaway PostgreSQL 16 schema."""
    dsn = os.getenv("PROOFMESH_DATABASE_URL") or os.getenv("DATABASE_URL")
    if not dsn:
        if os.getenv("PROOFMESH_REQUIRE_PG_TEST") == "1":
            pytest.fail("PROOFMESH_REQUIRE_PG_TEST=1 requires PROOFMESH_DATABASE_URL")
        pytest.skip("PROOFMESH_DATABASE_URL not set")
    from proofmesh.db import ProofMeshDB
    from proofmesh.pg import temporary_schema

    with temporary_schema(dsn, prefix="pm_core") as (resolved, schema):
        with closing(ProofMeshDB(resolved, schema=schema)) as db:
            yield db
