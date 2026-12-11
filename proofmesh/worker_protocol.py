"""Worker-only protocol constants shared with the verifier pool.

Kept free of database/service imports so an independent Worker can package it.
"""

from .admission import WORKER


JOB_CLASSES = ("SHORT", "LONG")
MEMORY_TIERS = ("8g", "16g", "32g")


def worker_job_classes(classes):
    if isinstance(classes, str):
        classes = [part.strip().upper() for part in classes.split(",") if part.strip()]
    if (not isinstance(classes, (list, tuple)) or not classes
            or any(value not in JOB_CLASSES for value in classes)):
        raise ValueError("job classes must be a non-empty subset of SHORT, LONG")
    return tuple(dict.fromkeys(classes))


def worker_identity(worker_id, backend):
    if not isinstance(worker_id, str) or not WORKER.fullmatch(worker_id):
        raise ValueError("invalid worker_id")
    if backend not in ("mock", "lean"):
        raise ValueError("backend must be lean or mock")
