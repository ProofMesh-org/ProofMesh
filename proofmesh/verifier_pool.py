"""Durable compiler queue for a single HTTP coordinator and outbound workers."""

import json
import math
import re
import sys
import time
import uuid
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import asdict

from . import __version__
from .updater import is_newer_version, parse_semver
from .db import ProofMeshDB
from .verifier import VerificationChecks, VerifyResult, configured_timeout, prepare_source


KINDS = ("L1", "L2", "AXIOMS")
STATUSES = ("QUEUED", "CLAIMED", "DONE", "FAILED", "EXPIRED")


_requester = ContextVar("verification_requester", default=(None, None))


@contextmanager
def verification_requester(member_id, *, authenticated=True):
    token = _requester.set((member_id, member_id if authenticated else None))
    try:
        yield
    finally:
        _requester.reset(token)


class LeaseConflict(ValueError):
    pass


def worker_identity(worker_id, backend):
    if not isinstance(worker_id, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}", worker_id):
        raise ValueError("invalid worker_id")
    if backend not in ("mock", "lean"):
        raise ValueError("backend must be lean or mock")


def validated_result(payload):
    if not isinstance(payload, dict) or set(payload) != VerifyResult.__dataclass_fields__.keys():
        raise ValueError("expected VerifyResult fields")
    result = VerifyResult(**payload)
    if (any(type(v) is not bool for v in (result.ok, result.guard_ok, result.compiler_checked))
            or any(not isinstance(v, str) for v in (result.backend, result.diagnostic, result.verifiable_fact,
                                                     result.lean_error_digest))
            or not isinstance(result.errors, list) or any(not isinstance(e, str) for e in result.errors)
            or type(result.duration_ms) is not int):
        raise ValueError("invalid VerifyResult")
    peak = result.peak_rss_mb
    if peak is not None and (type(peak) not in (int, float) or not 0 <= peak <= sys.float_info.max):
        raise ValueError("invalid peak_rss_mb")
    result.ok = result.ok and result.guard_ok and not result.errors
    return result


def pool_status(db, mode, backend, worker_stale_seconds=90):
    with db.transaction(write=False) as conn:
        return pool_snapshot(conn, mode, backend, worker_stale_seconds, time.time())


def pool_snapshot(conn, mode, backend, worker_stale_seconds, now):
    jobs = dict.fromkeys(STATUSES, 0)
    workers = [dict(r) for r in conn.execute("SELECT * FROM verifier_workers ORDER BY worker_id")]
    jobs.update(conn.execute("SELECT status, count(*) FROM verification_jobs GROUP BY status"))
    for worker in workers:
        worker["trusted"] = bool(worker["trusted"])
        worker["capabilities"] = json.loads(worker["capabilities"])
        worker["capabilities"].setdefault("only_own", False)
        if not worker["trusted"]:
            worker["capabilities"]["only_own"] = True
        online = now - worker["last_heartbeat_at"] <= worker_stale_seconds
        worker["update_available"] = is_newer_version(worker["worker_version"], __version__)
        worker["status"] = "ONLINE" if online else "STALE"
    return dict(verifier_mode=mode, backend=backend, jobs=jobs, workers=workers,
                online_workers=sum(w["status"] == "ONLINE" for w in workers))


class RemoteVerifier(VerificationChecks):
    mode = "remote"

    def __init__(self, db: ProofMeshDB, backend="lean", *, l1_timeout=None, l2_timeout=None, job_lease_ttl=60,
                 worker_stale_seconds=90, l2_enabled=False, affinity_grace_seconds=3.0, max_in_flight_jobs_per_member=None):
        if backend not in ("lean", "mock"):
            raise ValueError("backend must be lean or mock")
        for value in (job_lease_ttl, worker_stale_seconds):
            if type(value) not in (float, int) or not math.isfinite(value) or value <= 0:
                raise ValueError("worker and lease timeouts must be positive")
        if (type(affinity_grace_seconds) not in (int, float) or not math.isfinite(affinity_grace_seconds)
                or affinity_grace_seconds < 0):
            raise ValueError("affinity grace must be finite and nonnegative")
        self.affinity_grace_seconds = affinity_grace_seconds
        self.db = db
        self.backend = backend
        self.l1_timeout = configured_timeout(l1_timeout, "l1_timeout", 180)
        self.l2_timeout = configured_timeout(l2_timeout, "l2_timeout", 930)
        self.job_lease_ttl = job_lease_ttl
        self.worker_stale_seconds = worker_stale_seconds
        self.l2_image = "remote" if l2_enabled else None
        self._cond = db.verification_changed
        self._closed = False
        self.max_in_flight_jobs_per_member = configured_timeout(
            max_in_flight_jobs_per_member, "max_inflight_jobs_per_member", 4)

    def close(self):
        with self._cond:
            self._closed = True
            self._cond.notify_all()

    def pool_status(self, db=None):
        return pool_status(db or self.db, self.mode, self.backend, self.worker_stale_seconds)

    def _check(self, source, signature, allow_sorry, target_module, allowed_imports, l2, audit_target=None):
        kind = "L2" if l2 else ("AXIOMS" if audit_target and signature is None else "L1")
        backend = "docker" if l2 else self.backend
        allowed_imports = sorted(allowed_imports or ())
        source, guard, errors = prepare_source(source, signature, allow_sorry, target_module, allowed_imports,
                                              l2, target_module if l2 else audit_target)
        if errors:
            return VerifyResult(False, guard.ok, errors, " ".join(" ".join(errors).split())[:300], "",
                                0, None, backend, False, "\n".join(errors)[:4096])
        if l2 and not self.l2_image:
            return VerifyResult.failure(backend, "remote L2 is disabled")
        deadline = time.monotonic() + (self.l2_timeout if l2 else self.l1_timeout)
        job_id = uuid.uuid4().hex
        requester, member = _requester.get()
        with self._cond:
            if self._closed:
                return VerifyResult.failure(backend, "remote verifier closed")
            with self.db.transaction() as conn:
                if member is not None:
                    # A URL-safe namespace keeps ownership durable without changing worker affinity.
                    prefix = member + "~"
                    active = conn.execute("""SELECT count(*) FROM verification_jobs
                        WHERE status IN ('QUEUED','CLAIMED') AND (instr(job_id, ?)=1 OR preferred_member_id=?)""",
                        (prefix, member)).fetchone()[0]
                    if active >= self.max_in_flight_jobs_per_member:
                        raise ValueError("in-flight verification job limit reached for member")
                    job_id = prefix + job_id
                draft = allow_sorry and kind == "L1"
                requester = requester if draft else None
                now = time.time()
                affinity_until = now if requester is not None else None
                if requester is not None and self.affinity_grace_seconds > 0:
                    workers = conn.execute("""SELECT capabilities FROM verifier_workers
                        WHERE member_id=? AND backend=? AND last_heartbeat_at>=? AND active_jobs<max_concurrency""",
                        (requester, self.backend, now - self.worker_stale_seconds))
                    kinds = (json.loads(row["capabilities"]).get("kinds") for row in workers)
                    if any(isinstance(supported, list) and kind in supported for supported in kinds):
                        affinity_until = now + self.affinity_grace_seconds
                expires_at = now + (self.l2_timeout if l2 else self.l1_timeout) + 60
                conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,expected_signature,
                    allow_sorry,target_module,allowed_imports,audit_target,created_at,preferred_member_id,affinity_until,trust_tier,expires_at)
                    VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                    (job_id, kind, self.backend, source, signature, allow_sorry, target_module,
                     json.dumps(allowed_imports), audit_target, now, requester, affinity_until,
                     "DRAFT" if draft else "AUTHORITATIVE", expires_at))
            self._cond.notify_all()
            while True:
                with self.db.transaction() as conn:
                    job = conn.execute("SELECT status,result_json,lease_expires_at FROM verification_jobs WHERE job_id=?",
                                       (job_id,)).fetchone()
                    if job["status"] in ("DONE", "FAILED", "EXPIRED"):
                        return VerifyResult(**json.loads(job["result_json"]))
                    remaining = deadline - time.monotonic()
                    if self._closed or remaining <= 0:
                        msg = ("remote verifier closed" if self._closed else
                               "remote verification timed out (no verifier completed job in time)")
                        result = VerifyResult.failure(backend, msg)
                        conn.execute("""UPDATE verification_jobs SET status='EXPIRED', source='', completed_at=?, result_json=?
                                        WHERE job_id=?""", (time.time(), json.dumps(asdict(result)), job_id))
                        self._cond.notify_all()
                        return result
                if job["lease_expires_at"] is not None:
                    remaining = min(remaining, job["lease_expires_at"] - time.time())
                if remaining <= 0:
                    self.db.reclaim_expired_verification_jobs()
                self._cond.wait(max(0.05, remaining))

    def record_heartbeat(self, worker_id, *, member_id=None, trusted: bool, backend, max_concurrency=1, active_jobs=0,
                         capabilities=None, worker_version="unknown"):
        if not isinstance(worker_version, str) or len(worker_version.encode()) > 40:
            raise ValueError("worker_version must be a string of at most 40 bytes")
        worker_version = worker_version.strip() or "unknown"
        if not worker_version.isprintable():
            raise ValueError("invalid worker_version")
        worker_identity(worker_id, backend)
        # The version is self-reported, so this only rejects values that cannot be a release at all.
        # A version above the Host's is accepted on purpose: nothing trusts a higher worker_version,
        # while rejecting it would strand canary workers during a rolling upgrade.
        if backend == "lean" and worker_version != "unknown" and parse_semver(worker_version) is None:
            raise ValueError("lean worker_version must be a release version such as 2.11.0")
        if (type(max_concurrency) is not int or type(active_jobs) is not int
                or not 1 <= max_concurrency < 2**63 or not 0 <= active_jobs <= max_concurrency
                or (capabilities is not None and not isinstance(capabilities, dict))):
            raise ValueError("invalid worker capacity or capabilities")
        if not trusted:
            if not member_id:
                raise PermissionError("draft verifier requires a member identity")
            capabilities = {**(capabilities or {}), "only_own": True}
        with self.db.transaction() as conn:
            now = time.time()
            updated = conn.execute("""INSERT INTO verifier_workers(worker_id,member_id,backend,max_concurrency,
                active_jobs,capabilities,last_heartbeat_at,worker_version,trusted) VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(worker_id)
                DO UPDATE SET trusted=excluded.trusted,backend=excluded.backend,max_concurrency=excluded.max_concurrency,
                active_jobs=excluded.active_jobs,capabilities=excluded.capabilities,worker_version=excluded.worker_version,
                last_heartbeat_at=excluded.last_heartbeat_at WHERE member_id IS excluded.member_id""",
                (worker_id, member_id, backend, max_concurrency, active_jobs, json.dumps(capabilities or {}), now, worker_version, trusted))
            if not updated.rowcount:
                raise ValueError("worker_id registered to another member")
        return dict(ok=True, worker_id=worker_id, server_time=now, host_version=__version__,
                    update_available=is_newer_version(worker_version, __version__), target_tag=f"v{__version__}")

    def claim_job(self, worker_id, *, member_id=None, trusted: bool, backend, kinds=("L1", "AXIOMS"), wait_seconds=0, only_own=False):
        worker_identity(worker_id, backend)
        if not isinstance(kinds, (list, tuple)) or not kinds or any(k not in KINDS for k in kinds):
            raise ValueError("invalid job kinds")
        if type(wait_seconds) not in (float, int) or not 0 <= wait_seconds <= 30:
            raise ValueError("wait_seconds must be between 0 and 30")
        if type(only_own) is not bool:
            raise ValueError("only_own must be boolean")
        only_own = only_own or not trusted
        if only_own and not member_id:
            raise ValueError("only_own requires a member-scoped token")
        deadline = time.monotonic() + wait_seconds
        with self._cond:
            with self.db.transaction() as conn:
                touched = conn.execute("""INSERT INTO verifier_workers(worker_id,member_id,backend,last_heartbeat_at,trusted)
                    VALUES(?,?,?,?,?) ON CONFLICT(worker_id) DO UPDATE SET last_heartbeat_at=excluded.last_heartbeat_at,
                    trusted=excluded.trusted,backend=excluded.backend WHERE member_id IS excluded.member_id RETURNING worker_version,capabilities""",
                    (worker_id, member_id, backend, time.time(), trusted))
                worker = touched.fetchone()
                if worker is None:
                    raise ValueError("worker_id registered to another member")
                # A worker may only claim the kinds its heartbeat declared; L2 needs an image, so it is
                # never implicit. Checked inside the transaction so a rejected claim leaves no worker row.
                declared = json.loads(worker["capabilities"]).get("kinds")
                kinds = [kind for kind in kinds if kind in (declared if isinstance(declared, list) else ("L1", "AXIOMS"))]
                if not kinds:
                    raise ValueError("worker has not registered support for the requested job kinds")
            # Earlier workers lack v2.10.0 minimal bwrap rootfs isolation and kernel cgroup enforcement.
            if backend == "lean" and (parse_semver(worker["worker_version"]) or ()) < (2, 10, 0):
                kinds = [kind for kind in kinds if kind == "L2"]
                if not kinds:
                    raise ValueError("Lean L1 requires a heartbeat from a v2.10.0 or newer worker")
            slots = ",".join("?" for _ in kinds)
            while not self._closed:
                self.db.reclaim_expired_verification_jobs()
                with self.db.transaction() as conn:
                    now = time.time()
                    if only_own:
                        eligible = "trust_tier='DRAFT' AND preferred_member_id=? ORDER BY created_at,rowid"
                        params = (member_id,)
                    else:
                        eligible = """(preferred_member_id IS NULL OR preferred_member_id=? OR
                            affinity_until IS NULL OR affinity_until<=?)
                            ORDER BY CASE WHEN preferred_member_id=? THEN 0 ELSE 1 END,created_at,rowid"""
                        params = (member_id, now, member_id)
                    job = conn.execute(f"""UPDATE verification_jobs SET status='CLAIMED',worker_id=?,worker_member_id=?,
                        started_at=?,lease_expires_at=?,attempts=attempts+1,lease_epoch=lease_epoch+1 WHERE job_id=(
                        SELECT job_id FROM verification_jobs WHERE status='QUEUED' AND backend=? AND kind IN ({slots})
                        AND (SELECT COUNT(*) FROM verification_jobs WHERE status='CLAIMED' AND worker_id=?) <
                            (SELECT max_concurrency FROM verifier_workers WHERE worker_id=?)
                        AND {eligible} LIMIT 1) RETURNING *""",
                        (worker_id, member_id, now, now + self.job_lease_ttl, backend, *kinds,
                         worker_id, worker_id, *params)).fetchone()
                    if job:
                        conn.execute("""UPDATE verifier_workers SET active_jobs=MIN(max_concurrency,active_jobs+1)
                                        WHERE worker_id=?""", (worker_id,))
                        claimed = dict(job)
                        claimed.update(allowed_imports=json.loads(job["allowed_imports"]),
                                       allow_sorry=bool(job["allow_sorry"]), lease_ttl=self.job_lease_ttl)
                        self._cond.notify_all()
                        return {"job": claimed}
                    expiry = conn.execute("""SELECT MIN(lease_expires_at) FROM verification_jobs
                                             WHERE status='CLAIMED'""").fetchone()[0]
                    affinity = None
                    if wait_seconds and not only_own:
                        affinity = conn.execute(f"""SELECT MIN(affinity_until) FROM verification_jobs
                            WHERE status='QUEUED' AND backend=? AND kind IN ({slots}) AND affinity_until>?""",
                            (backend, *kinds, now)).fetchone()[0]
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                for wake_at in (expiry, affinity):
                    if wake_at is not None:
                        remaining = min(remaining, wake_at - time.time())
                self._cond.wait(max(0.05, remaining))
        return {"job": None}

    @staticmethod
    def _active_job(conn, job_id, worker_id, lease_epoch, member_id, now, trusted):
        if type(lease_epoch) is not int or lease_epoch < 0 or not isinstance(worker_id, str):
            raise ValueError("invalid lease epoch or worker_id")
        job = conn.execute("""SELECT status,lease_expires_at,lease_epoch,worker_id,worker_member_id,kind,backend,
                              trust_tier,preferred_member_id,started_at
                              FROM verification_jobs WHERE job_id=?""", (job_id,)).fetchone()
        if job is None:
            raise KeyError(job_id)
        if not trusted and (not member_id or job["trust_tier"] != "DRAFT" or job["preferred_member_id"] != member_id):
            raise PermissionError("draft verifier may only access its member’s draft jobs")
        if (job["status"] != "CLAIMED" or job["lease_expires_at"] <= now or job["lease_epoch"] != lease_epoch
                or job["worker_id"] != worker_id or job["worker_member_id"] != member_id):
            raise LeaseConflict("active job lease required")
        return job

    def heartbeat_job(self, job_id, worker_id, lease_epoch, *, member_id=None, trusted: bool):
        with self.db.transaction() as conn:
            now = time.time()
            self._active_job(conn, job_id, worker_id, lease_epoch, member_id, now, trusted)
            expiry = now + self.job_lease_ttl
            conn.execute("UPDATE verification_jobs SET lease_expires_at=? WHERE job_id=?", (expiry, job_id))
        return dict(ok=True, lease_expires_at=expiry)

    def complete_job(self, job_id, worker_id, lease_epoch, result_payload, *, member_id=None, trusted: bool):
        with self._cond, self.db.transaction() as conn:
            now = time.time()
            job = self._active_job(conn, job_id, worker_id, lease_epoch, member_id, now, trusted)
            result = validated_result(result_payload)
            backend = "docker" if job["kind"] == "L2" else job["backend"]
            if result.backend != backend or (result.ok and backend != "mock" and not result.compiler_checked):
                raise ValueError("result does not match requested compiler")
            # The Host's own claim-to-completion window bounds the reported compile time.
            ceiling = max(self.l1_timeout, self.l2_timeout) * 1000
            if job["started_at"] is not None:
                ceiling = min(ceiling, int((now - job["started_at"]) * 1000))
            result.duration_ms = max(0, min(result.duration_ms, ceiling, 2**63 - 1))
            conn.execute("""UPDATE verification_jobs SET status='DONE',source='',completed_at=?,result_json=? WHERE job_id=?""",
                         (now, json.dumps(asdict(result)), job_id))
            conn.execute("""UPDATE verifier_workers SET jobs_completed=jobs_completed+?,jobs_failed=jobs_failed+?,
                         total_compile_ms=total_compile_ms+?,last_heartbeat_at=? WHERE worker_id=?""",
                         (int(result.ok), int(not result.ok), result.duration_ms, now, worker_id))
            self._cond.notify_all()
        return {"ok": True}
