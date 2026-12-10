"""Read-only proof snapshots and bounded status reports for the private submission gateway."""

import json
import re
import time

from .admin import GITHUB_LOGIN
from .service import CATALOGUE_PAUSE_TAG, GOLDBACH_GAP_ID as GAP

GATEWAY_STATES = {"claiming", "claimed", "submitting", "submitted", "checking", "kernel_verified",
                  "accepted", "rejected", "expired", "released", "error", "blocked"}


def gateway_snapshot(settings, task_id=None, *, submit_format=None):
    with settings.lock:
        settings.refresh()
        result = dict(account=settings.goldbach_account, mode=settings.goldbach_claim_mode,
                      submit_format=submit_format or settings.goldbach_submit_format)
    service = settings.service
    with service.db.transaction(write=False) as conn:
        if task_id is None:
            rows = conn.execute("""SELECT t.task_id FROM tasks t JOIN nodes n USING(task_id)
                WHERE t.backend='lean' AND t.task_id LIKE 'L-%' AND n.status IN ('DECOMPOSED','VERIFIED')
                GROUP BY t.task_id ORDER BY (t.merged_source IS NOT NULL) DESC,t.task_id""")
            return {**result, "candidates": [row[0] for row in rows]}
        task = conn.execute("""SELECT t.task_id,t.backend,t.frozen_statement,t.shared_prelude,t.module_name,t.imports,
                t.merge_version,t.status,t.dispatch_enabled,t.tags,n.node_id AS root,
                EXISTS(SELECT 1 FROM nodes p WHERE p.task_id=t.task_id
                       AND p.status IN ('DECOMPOSED','VERIFIED') AND
                       (SELECT v.backend='lean' AND v.compiler_checked!=0 AND v.ok!=0 FROM verifications v
                        WHERE v.node_id=p.node_id AND v.tier='L1' ORDER BY v.run_id DESC LIMIT 1)) AS progress,
                EXISTS(SELECT 1 FROM certificate_jobs c WHERE c.task_id=t.task_id AND c.status='READY'
                       AND c.merge_version=t.merge_version) AS certificate_ready,
                CASE WHEN t.backend='lean' AND ((t.status='PREFLIGHT_PASSED' AND
                       (SELECT v.backend='docker' AND v.compiler_checked!=0 AND v.ok!=0 FROM verifications v
                        WHERE v.node_id=n.node_id AND v.tier='L2' ORDER BY v.run_id DESC LIMIT 1))
                       OR EXISTS(
                       SELECT 1 FROM certificate_jobs c WHERE c.task_id=t.task_id AND c.status='READY'
                       AND c.merge_version=t.merge_version)) THEN t.merged_source END AS source
                FROM tasks t JOIN nodes n ON n.task_id=t.task_id AND n.parent_node_id IS NULL
                WHERE t.task_id=?""", (task_id,)).fetchone()
    if task is None:
        raise KeyError(task_id)
    task = dict(task)
    task["catalogue_paused"] = CATALOGUE_PAUSE_TAG in json.loads(task.pop("tags"))
    if result["submit_format"] == "kproof" and not (settings.certificates_enabled and task["certificate_ready"]):
        task["source"] = None
    return {**result, **task, "imports": json.loads(task["imports"])}


def gateway_report(body):
    if not isinstance(body, dict) or set(body) != {"jobs"} or not isinstance(body["jobs"], list) or len(body["jobs"]) > 100:
        raise ValueError("invalid gateway report")
    for job in body["jobs"]:
        if not isinstance(job, dict) or set(job) != {"task", "account", "state", "version", "submission_id", "published_sha", "diagnostic"}:
            raise ValueError("invalid gateway job")
        if (not GAP.fullmatch(job["task"]) or len(job["task"]) > 200 or not GITHUB_LOGIN.fullmatch(job["account"])
                or not isinstance(job["diagnostic"], str) or len(job["diagnostic"]) > 512
                or job["state"] not in GATEWAY_STATES or type(job["version"]) is not int or job["version"] < 0
                or not re.fullmatch(r"[A-Za-z0-9_-]{0,128}", job["submission_id"])
                or not re.fullmatch(r"(?:[a-f0-9]{40})?", job["published_sha"])):
            raise ValueError("invalid gateway job fields")
    return {"jobs": body["jobs"], "at": time.time()}
