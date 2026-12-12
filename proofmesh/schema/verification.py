"""Verifier fleet, queues, and results."""

from ._source import ddl_group

BACKFILL_WORKER_OWNERS = """
    INSERT INTO verifier_worker_owners(worker_id, member_id)
    SELECT worker_id, member_id FROM verifier_workers
    ON CONFLICT (worker_id) DO NOTHING
"""
DDL = ddl_group("verification")
