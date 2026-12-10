"""Worker-only protocol constants shared with the verifier pool.

Kept free of database/service imports so an independent Worker can package it.
"""

from .admission import WORKER


JOB_CLASSES = ("SHORT", "LONG")


def worker_identity(worker_id, backend):
    if not isinstance(worker_id, str) or not WORKER.fullmatch(worker_id):
        raise ValueError("invalid worker_id")
    if backend not in ("mock", "lean"):
        raise ValueError("backend must be lean or mock")
