"""Versioned, asynchronous KProof exports for merged tasks."""

import base64
import json
import time

from . import broadcasts
from .admission import SHA256, digest
from .guard import check_lean_source
from .module_registry import TrustedModuleRegistry
from .overlays import merged_overlay_plan, module_manifest
from .verifier_modules import extension_imports, worker_supports_imports, worker_supports_profile
from .verifier_health import worker_instance_can_claim
from .db import expire_certificate_jobs
from .goldbach_contract import DEPENDENCY, KPROOF_MAGIC, MAX_KPROOF_BYTES


# Shared with the read-only dispatch pilot. The caller verifies an advanced admission.
ELIGIBLE_CERTIFICATES = f"""FROM certificate_jobs c JOIN tasks t USING(task_id)
    JOIN verifier_workers AS worker ON worker.worker_id=:worker AND worker.backend='lean'
    WHERE {worker_supports_imports("'L1'", "c.required_imports", certificate=True)}
    AND {worker_supports_profile("'L1'", "c.overlay_profile")}
    AND (c.overlay_profile IS NULL OR pm_json_type(worker.capabilities,'$.certificate_overlays')='true')
    AND c.status='QUEUED' AND c.baseline_id=:baseline AND t.merge_version=c.merge_version AND t.merged_source IS NOT NULL
    AND NOT EXISTS(SELECT 1 FROM certificate_jobs WHERE status='CLAIMED' AND worker_id=:worker)
    AND (SELECT count(*) FROM verification_jobs WHERE status='CLAIMED' AND worker_id=:worker) <
        worker.max_concurrency"""

# Only the mutating claim path has the live, operator-derived environments. The
# read-only dispatch pilot retains its existing admission and inventory preview.
ELIGIBLE_CERTIFICATE_ENVIRONMENT = """AND (c.required_modules='[]' OR (
    pm_json_num(worker.capabilities,'$.profile_inventory_at')>=:now-:stale
    AND EXISTS(SELECT 1 FROM pm_json_each(:environments) env WHERE pm_json_text(env.value,'$.kind')='L1'
        AND pm_json_text(env.value,'$.baseline_id')=c.baseline_id
        AND (pm_json_text(env.value,'$.profile')=c.required_profile OR pm_json_text(env.value,'$.profile')='heavy')
        AND NOT EXISTS(SELECT 1 FROM pm_json_each(c.required_modules) needed WHERE NOT EXISTS (
            SELECT 1 FROM pm_json_each(env.value,'$.modules') available WHERE available.value=needed.value)))))"""


def source_digest(source):
    return digest(source.encode("utf-8"))


def _certificate_payload(value, job, module_name):
    if (not isinstance(value, dict) or value.keys() != {"source_sha256", "kproof_sha256", "kproof", "dependencies"}
            or value["source_sha256"] != job["source_sha256"] or not isinstance(value["kproof"], str)
            or len(value["kproof"]) > (MAX_KPROOF_BYTES + 2) // 3 * 4):
        raise ValueError("invalid certificate payload or source version")
    try:
        artifact = base64.b64decode(value["kproof"], validate=True)
    except (ValueError, UnicodeError):
        raise ValueError("invalid KProof encoding") from None
    checksum = digest(artifact)
    if (not len(KPROOF_MAGIC) < len(artifact) <= MAX_KPROOF_BYTES
            or not artifact.startswith(KPROOF_MAGIC) or value["kproof_sha256"] != checksum):
        raise ValueError("invalid KProof format, size or digest")
    dependencies = value["dependencies"]
    if not isinstance(dependencies, list) or len(dependencies) > 4096:
        raise ValueError("invalid certificate dependencies")
    seen = {module_name}
    for dep in dependencies:
        if (not isinstance(dep, dict) or dep.keys() != {"module", "sha256"}
                or not isinstance(dep["module"], str) or not DEPENDENCY.fullmatch(dep["module"])
                or dep["module"] in seen or not isinstance(dep["sha256"], str) or not SHA256.fullmatch(dep["sha256"])):
            raise ValueError("invalid certificate dependency")
        seen.add(dep["module"])
    return artifact, checksum, json.dumps(dependencies)


class CertificateQueue:
    def __init__(self, pool):
        self.pool = pool
        self.db = pool.db

    @staticmethod
    def _plan(conn, task, source, policy):
        snapshot = json.loads(task["trusted_module_versions"] or "{}")
        if snapshot.get("modules"):
            imports = extension_imports(check_lean_source(source).imports)
            baseline, required_profile, required_modules = TrustedModuleRegistry.requirements(imports, snapshot)
            if required_modules:
                if baseline != policy.baseline_id:
                    raise ValueError("frozen audited modules do not match the approved verifier baseline")
                return "[]", json.dumps(required_modules), None, required_profile, json.dumps(required_modules)
        plan = merged_overlay_plan(conn, source, task["overlay_pins"])
        return *plan, None, "[]"

    def plan(self, conn, task_id, source):
        task = conn.execute("SELECT overlay_pins,trusted_module_versions FROM tasks WHERE task_id=?", (task_id,)).fetchone()
        return self._plan(conn, task, source, self.pool.policy())

    @staticmethod
    def _schedule(conn, task_id, merge_version, source, policy, now):
        task = conn.execute("SELECT overlay_pins,trusted_module_versions FROM tasks WHERE task_id=?", (task_id,)).fetchone()
        plan = CertificateQueue._plan(conn, task, source, policy)
        conn.execute("""INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,baseline_json,created_at,
                        overlay_modules,required_imports,overlay_profile,required_profile,required_modules)
                        VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(task_id) DO NOTHING""",
                     (task_id, merge_version, source_digest(source), policy.baseline_id, json.dumps(policy.baseline), now, *plan))

    def schedule(self, conn, task_id, merge_version, source):
        # Every merged Lean task now queues a certificate: the Worker's own heavy
        # image runs the export locally, so there is no separate Goldbach policy gate.
        self._schedule(conn, task_id, merge_version, source, self.pool.policy(), time.time())

    def claim(self, worker_id, *, member_id, session, paused=False, instance_id=None):
        with self.db.transaction() as conn:
            now = time.time()
            grant = self.pool.policy().authorize(conn, session, member_id, worker_id, now, claiming=True, advanced=True)
            if not worker_instance_can_claim(conn, worker_id, instance_id):
                return {"job": None}
            schedule = broadcasts.policy(conn, now)
            if paused or schedule["mode"] == "pause" or not self.pool._can_take_long(conn, worker_id, now, "CERTIFICATE"):
                return {"job": None}
            expire_certificate_jobs(conn, now)
            worker = conn.execute("SELECT * FROM verifier_workers WHERE worker_id=?", (worker_id,)).fetchone()
            environments = self.pool._claim_environments(self.pool.policy(), worker, ["L1"], now)
            row = conn.execute(f"""UPDATE certificate_jobs SET status='CLAIMED',worker_id=:worker,worker_admission=:admission,image=:image,
                lease_epoch=lease_epoch+1,attempts=attempts+1,lease_expires_at=:expires WHERE task_id=(
                SELECT c.task_id {ELIGIBLE_CERTIFICATES} {ELIGIBLE_CERTIFICATE_ENVIRONMENT}
                AND (:target IS NULL OR c.task_id=:target) ORDER BY c.created_at,c.task_id LIMIT 1)
                RETURNING task_id,merge_version,source_sha256,baseline_id,baseline_json,lease_epoch,overlay_modules,required_imports,
                          overlay_profile,required_profile,required_modules""",
                dict(target=schedule["task_id"], worker=worker_id, admission=grant['token_hash'], image=None, expires=now+self.pool.job_lease_ttl,
                     baseline=grant['baseline_id'], environments=json.dumps(environments), now=now,
                     stale=self.pool.worker_stale_seconds)).fetchone()
            if row is None:
                return {"job": None}
            conn.execute("UPDATE verifier_workers SET active_jobs=LEAST(max_concurrency,active_jobs+1) WHERE worker_id=?",
                         (worker_id,))
            task = conn.execute("""SELECT module_name,frozen_statement,merged_source,allowed_imports FROM tasks
                                   WHERE task_id=?""", (row["task_id"],)).fetchone()
            required_modules = json.loads(row["required_modules"])
            trusted_image = None
            if required_modules:
                # worker_bindings was an override list for the removed image
                # whitelist; the lease is bound by the environment fingerprint now.
                binding = self.pool.policy().worker_bindings.get(worker_id)
                if binding:
                    trusted_image = binding["image"]
            result = dict(task_id=row["task_id"], merge_version=row["merge_version"], source_sha256=row["source_sha256"],
                          overlay_modules=json.loads(row["overlay_modules"]), required_imports=json.loads(row["required_imports"]),
                          overlay_profile=row["overlay_profile"], required_profile=row["required_profile"],
                          required_modules=required_modules, lease_epoch=row["lease_epoch"], lease_ttl=self.pool.job_lease_ttl,
                          baseline=json.loads(row["baseline_json"]), module=task["module_name"],
                          statement=task["frozen_statement"], source=task["merged_source"],
                          allowed_imports=json.loads(task["allowed_imports"]))
            if trusted_image is not None:
                result["trusted_image"] = trusted_image
            return {"job": result}

    def _active(self, conn, task_id, merge_version, worker_id, lease_epoch, member_id, session, now):
        grant = self.pool.policy().authorize(conn, session, member_id, worker_id, now, advanced=True)
        if type(merge_version) is not int or type(lease_epoch) is not int:
            raise ValueError("expected certificate merge version and lease epoch")
        job = conn.execute("""SELECT c.*,t.module_name,t.merged_source,t.merge_version AS current_version
                              FROM certificate_jobs c JOIN tasks t USING(task_id) WHERE task_id=?""",
                           (task_id,)).fetchone()
        if (job is None or job["status"] != "CLAIMED" or job["lease_expires_at"] <= now
                or job["merge_version"] != merge_version or job["current_version"] != merge_version
                or job["lease_epoch"] != lease_epoch or job["worker_id"] != worker_id or job["worker_admission"] != grant["token_hash"]
                or job["baseline_id"] != grant["baseline_id"] or job["merged_source"] is None
                or source_digest(job["merged_source"]) != job["source_sha256"]):
            raise FileExistsError("active certificate lease and matching merged source required")
        return job

    def heartbeat(self, task_id, merge_version, worker_id, lease_epoch, *, member_id, session):
        with self.db.transaction() as conn:
            now = time.time()
            self._active(conn, task_id, merge_version, worker_id, lease_epoch, member_id, session, now)
            expires = now + self.pool.job_lease_ttl
            conn.execute("UPDATE certificate_jobs SET lease_expires_at=? WHERE task_id=?", (expires, task_id))
        return {"ok": True, "lease_expires_at": expires}

    def complete(self, task_id, merge_version, worker_id, lease_epoch, *, member_id, session, result=None, error=None):
        with self.pool._cond, self.db.transaction() as conn:
            job = self._active(conn, task_id, merge_version, worker_id, lease_epoch, member_id, session, time.time())
            if error is not None:
                if result is not None or not isinstance(error, str) or not 0 < len(error) <= 1024:
                    raise ValueError("invalid certificate error")
                conn.execute("UPDATE certificate_jobs SET status='FAILED',diagnostic=? WHERE task_id=?", (error, task_id))
            else:
                payload = _certificate_payload(result, job, job["module_name"])
                conn.execute("""UPDATE certificate_jobs SET status='READY',diagnostic=NULL,artifact=?,
                                artifact_sha256=?,dependency_json=? WHERE task_id=?""", (*payload, task_id))
            self.pool._cond.notify_all()
        return {"ok": True}

    @staticmethod
    def _task(conn, task_id, role, member_id):
        if role not in ("admin", "planner"):
            raise PermissionError("certificate access requires task planner authorization")
        task = conn.execute("SELECT * FROM tasks WHERE task_id=?", (task_id,)).fetchone()
        if task is None:
            raise KeyError(task_id)
        if role == "planner" and member_id is not None and member_id not in [
                task["owner_planner"], *json.loads(task["co_planners"])]:
            raise PermissionError("certificate access requires task planner authorization")
        return task

    def fetch(self, task_id, role, member_id, *, download=False):
        with self.db.transaction(write=False) as conn:
            task = self._task(conn, task_id, role, member_id)
            job = conn.execute("""SELECT merge_version,source_sha256,baseline_json,status,lease_expires_at,attempts,
                                  diagnostic,artifact_sha256,dependency_json,image,overlay_modules FROM certificate_jobs WHERE task_id=?""",
                               (task_id,)).fetchone()
            if job is None or job["merge_version"] != task["merge_version"] or not task["merged_source"]:
                return {"task_id": task_id, "task_status": task["status"], "status": "NOT_QUEUED"}
            status = job["status"]
            if status == "CLAIMED" and job["lease_expires_at"] <= time.time():
                status = "FAILED" if job["attempts"] >= 3 else "QUEUED"
            result = dict(task_id=task_id, task_status=task["status"], status=status, module=task["module_name"],
                          merge_version=job["merge_version"], source_sha256=job["source_sha256"],
                          baseline=json.loads(job["baseline_json"]), attempts=job["attempts"], diagnostic=job["diagnostic"])
            if status == "READY":
                result.update(kproof_sha256=job["artifact_sha256"], dependencies=json.loads(job["dependency_json"]),
                              worker_image=job["image"])
                if download:
                    artifact = conn.execute("SELECT artifact FROM certificate_jobs WHERE task_id=?", (task_id,)).fetchone()[0]
                    result["overlays"] = [module_manifest(conn, ref) for ref in json.loads(job["overlay_modules"])]
                    result.update(lean=task["merged_source"], statement=task["frozen_statement"],
                                  kproof=base64.b64encode(artifact).decode("ascii"))
            return result

    def retry(self, task_id, role, member_id):
        with self.db.transaction() as conn:
            now = time.time()
            task = self._task(conn, task_id, role, member_id)
            if task["status"] == "GOLDBACH_PROVED" or not task["merged_source"] or task["backend"] != "lean":
                raise ValueError("task has no merged Lean source")
            expire_certificate_jobs(conn, now)
            job = conn.execute("SELECT status FROM certificate_jobs WHERE task_id=?", (task_id,)).fetchone()
            policy = self.pool.policy()
            # The queue only exists when admission is configured, and a heavy Worker
            # has to pass the certificate probe before it may claim one. There is no
            # separate Goldbach policy gate any more.
            if job and (job["status"] == "CLAIMED" or job["status"] == "READY"):
                raise FileExistsError("certificate is already running or ready")
            if job is None:
                self._schedule(conn, task_id, task["merge_version"], task["merged_source"], policy, now)
            else:
                plan = self._plan(conn, task, task["merged_source"], policy)
                conn.execute("""UPDATE certificate_jobs SET status='QUEUED',created_at=?,baseline_id=?,baseline_json=?,
                                overlay_modules=?,required_imports=?,overlay_profile=?,required_profile=?,required_modules=?,
                                worker_id=NULL,worker_admission=NULL,lease_expires_at=NULL,attempts=0,diagnostic=NULL WHERE task_id=?""",
                             (now, policy.baseline_id, json.dumps(policy.baseline), *plan, task_id))
        return {"task_id": task_id, "status": "QUEUED"}
