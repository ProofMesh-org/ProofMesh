"""Verifier self-check reports, dispatch health and cooldown transitions."""

import json
import logging
import math
import os
import re
import secrets
from dataclasses import dataclass

from .verifier_modules import ENVIRONMENT_ID


LOG = logging.getLogger(__name__)
SELFCHECK_INTERVAL = 1800
MAX_SELFCHECK_INTERVAL = 86400
SELFCHECK_CONFIRM_SECONDS = 60
SELFCHECK_CHALLENGE_SECONDS = 180
SELFCHECK_START_WINDOW = 150
PROBE_PATHS = ("L1", "L1_MATHLIB", "L2", "CERTIFICATE")
LEAN_VERSION = r"[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?"
PROBE_MEASUREMENT_FIELDS = frozenset(("ok", "execution_class", "duration_ms", "local_environment_id",
                                      "lean_version", "reported_toolchain"))
TOOLCHAIN_TEXT = re.compile(r"[0-9A-Za-z.+/:_-]{1,120}")
COOLDOWN_FLOOR_SECONDS = 1
COOLDOWN_FIELDS = ("health_status", "last_selfcheck", "selfcheck_due_at", "cooldown_reason", "cooldown_until", "cooldown_note",
                   "capability_health", "probe_pending")


@dataclass(frozen=True)
class HealthPolicy:
    env_streak: int = 3
    env_window_seconds: int = 300
    env_min_samples: int = 5
    env_fault_ratio: float = 0.5
    cooldown_min_seconds: int = 60
    cooldown_max_seconds: int = 1800
    selfcheck_grace_seconds: int = 1200

    @classmethod
    def from_environment(cls):
        return cls(**{name: type(default)(os.getenv("PROOFMESH_VERIFIER_" + name.upper(), str(default)))
                      for name, default in vars(cls()).items()})

    def __post_init__(self):
        for name, value in vars(self).items():
            if type(value) not in (int, float) or not 0 < value <= 86400:
                raise ValueError(f"invalid verifier health setting {name}")
            if name != "env_fault_ratio" and type(value) is not int:
                raise ValueError(f"{name} must be an integer")
        if self.env_fault_ratio >= 1 or self.cooldown_min_seconds > self.cooldown_max_seconds:
            raise ValueError("invalid verifier fault ratio or cooldown bounds")


def valid_interval(value):
    return type(value) in (int, float) and 0 < value <= MAX_SELFCHECK_INTERVAL


def validate_selfcheck(report):
    if not isinstance(report, dict) or report.keys() != {"interval_seconds", "result"}:
        raise ValueError("invalid verifier self-check")
    interval, result = report["interval_seconds"], report["result"]
    if not valid_interval(interval):
        raise ValueError("invalid verifier self-check interval")
    if result is None:
        return interval, None
    if (not isinstance(result, dict) or result.keys() != {"id", "checks"}
            or not isinstance(result["id"], str) or not re.fullmatch(r"[a-f0-9]{32}", result["id"])
            or not isinstance(result["checks"], dict) or not result["checks"]
            or not result["checks"].keys() <= set(PROBE_PATHS)):
        raise ValueError("invalid verifier self-check result")
    for check in result["checks"].values():
        if (not isinstance(check, dict) or check.keys() != PROBE_MEASUREMENT_FIELDS
                or type(check["ok"]) is not bool
                or type(check["duration_ms"]) is not int or not 0 <= check["duration_ms"] < 2**63
                or (check["local_environment_id"] is not None
                    and (not isinstance(check["local_environment_id"], str)
                         or not ENVIRONMENT_ID.fullmatch(check["local_environment_id"])))
                or (check["lean_version"] is not None and (not isinstance(check["lean_version"], str)
                    or not re.fullmatch(r"[0-9A-Za-z.+-]{1,80}", check["lean_version"])))
                or (check["reported_toolchain"] is not None
                    and (not isinstance(check["reported_toolchain"], str)
                         or not TOOLCHAIN_TEXT.fullmatch(check["reported_toolchain"])))
                or check["execution_class"] not in ((None,) if check["ok"] else
                                                   ("ENV_FAULT", "RESOURCE_LIMIT", "TRANSPORT"))):
            raise ValueError("invalid verifier self-check measurement")
    return interval, result


def member_cooldown_scope(member, worker):
    return f"""member_id={member} AND (reason IS DISTINCT FROM 'WORKER_ID_CHURN' OR NOT EXISTS(
        SELECT 1 FROM verifier_worker_owners AS owner JOIN verifier_workers AS registered USING(worker_id)
        WHERE owner.worker_id={worker} AND (
            owner.first_seen_at < verifier_member_cooldowns.churn_since
            OR (registered.jobs_completed>0 AND registered.jobs_failed_env=0))))"""


def cooldown_deadline():
    return f"""GREATEST(COALESCE(worker.cooldown_until,0), COALESCE(worker.manual_cooldown_until,0),
        COALESCE((SELECT until FROM verifier_member_cooldowns
                  WHERE {member_cooldown_scope('worker.member_id', 'worker.worker_id')}),0))"""


def dispatch_probe_path(kind, mathlib):
    return f"""(CASE WHEN {kind} IN ('L2','CERTIFICATE') THEN {kind}
        WHEN ({mathlib})!=0 AND worker.backend='lean' THEN 'L1_MATHLIB' ELSE 'L1' END)"""


def dispatch_health(now=":now", kind="'L1'", mathlib="0"):
    path = dispatch_probe_path(kind, mathlib)
    return f"""{cooldown_deadline()}<={now} AND (worker.selfcheck_interval IS NULL OR (
        pm_json_bool_int(worker.selfcheck_state,'$.' || {path} || '.ok')=1
        AND pm_json_num(worker.selfcheck_state,'$.' || {path} || '.due_at')>{now}
        AND (({mathlib})=0 OR worker.backend='mock' OR {kind}!='L2' OR EXISTS(
            SELECT 1 FROM pm_json_each(worker.selfcheck_state,'$.L2.environment.imports') WHERE value='Mathlib'))))"""


def capability_status(worker, path, now):
    if worker.get("selfcheck_interval") is None:
        return "LEGACY"
    check = json.loads(worker.get("selfcheck_state") or "{}").get(path, {})
    if "ok" not in check:
        return "SELFCHECK_PENDING"
    if not check["ok"]:
        return "SELFCHECK_FAILED"
    if check["due_at"] <= now:
        return "SELFCHECK_STALE"
    return "HEALTHY"


def health_status(worker, now):
    if max(worker.get("cooldown_until") or 0, worker.get("principal_cooldown_until") or 0,
           worker.get("manual_cooldown_until") or 0) > now:
        return "COOLDOWN"
    return capability_status(worker, "L1", now)


def probe_plan(capabilities, backend, policy):
    """Describe the environment each probe must be executed in.

    The Worker runs inside the deployment image, so the plan is built from the
    tier, the approved baseline and the *local* environment identity the
    heartbeat reported -- never from an image digest.  The only in-place sandbox
    modes left are ``bwrap`` and ``none``; hard-coding ``docker`` here is what used
    to make every heavy self-check unmatchable.
    """
    sandbox = capabilities.get("selfcheck_sandbox", "none")
    if sandbox not in ("none", "bwrap"):
        sandbox = "none"
    identity = capabilities.get("local_environment_id")
    identity = identity if isinstance(identity, str) else None
    plan = {}
    for path in PROBE_PATHS:
        l2 = path == "L2"
        certificate = path == "CERTIFICATE"
        if l2 and (not isinstance(capabilities.get("kinds"), list) or "L2" not in capabilities["kinds"]):
            continue
        if certificate and capabilities.get("selfcheck_certificate") is not True:
            continue
        field = "l2_modules" if l2 else "modules"
        baseline = capabilities.get(field + "_baseline_id")
        toolchain = capabilities.get("selfcheck_l2_toolchain" if l2 else "toolchain")
        mathlib = capabilities.get("selfcheck_l2_mathlib_rev" if l2 else "mathlib_rev")
        imports = {"Lean"}
        if mathlib or capabilities.get("selfcheck_l2_mathlib_available" if l2 else "mathlib_available") is True:
            imports.add("Mathlib")
        modules = capabilities.get(field, ())
        if isinstance(modules, list) and "Batteries" in modules:
            imports.add("Batteries")
        # The image whitelist is gone: an approved baseline is enough to trust the
        # toolchain the selfcheck must match (the workspace is the environment).
        if policy and baseline == policy.baseline_id:
            toolchain = policy.baseline["lean_toolchain"]
            imports.update(module for probe in (policy.probes or {"mathlib": ["Mathlib"]}).values()
                           for module in probe)
        if path == "L1_MATHLIB" and (backend != "lean" or "Mathlib" not in imports):
            continue
        if path == "L1":
            imports = {"Lean"}
        plan[path] = dict(backend=backend, instance=capabilities.get("selfcheck_instance"), sandbox=sandbox,
                          environment_id=identity, toolchain=toolchain, mathlib_rev=mathlib,
                          baseline=baseline if isinstance(baseline, str) else None,
                          imports=["Lean", *sorted(imports - {"Lean"})])
    return plan


def record_event(conn, worker_id, now, event, reason, *, actor=None, until=None, previous_until=None, **details):
    payload = dict(worker_id=worker_id, at=now, event=event, reason=reason,
                   actor=actor, cooldown_until=until, previous_cooldown_until=previous_until, **details)
    conn.execute("""INSERT INTO verifier_health_events(worker_id,at,event,payload) VALUES(?,?,?,?)""",
                 (worker_id, now, event, json.dumps(payload, sort_keys=True)))
    return payload


def log_event(event):
    if event:
        LOG.info("verifier_health %s", json.dumps(event, sort_keys=True))


def worker_generation(conn, worker_id):
    return conn.execute("""SELECT instance_id,generation FROM verifier_worker_instances
        WHERE worker_id=? ORDER BY generation DESC LIMIT 1""", (worker_id,)).fetchone()


def register_worker_instance(conn, worker_id, instance_id, interval):
    current = worker_generation(conn, worker_id)
    if current is None:
        # Seed the generation from a Host that already knew the process identity.
        prior = conn.execute("""SELECT pm_json_text(capabilities,'$.selfcheck_instance')
            FROM verifier_workers WHERE worker_id=? AND selfcheck_interval IS NOT NULL""", (worker_id,)).fetchone()
        if prior and prior[0]:
            conn.execute("INSERT INTO verifier_worker_instances VALUES(?,?,1)", (worker_id, prior[0]))
            current = worker_generation(conn, worker_id)
    if current and current["instance_id"] == instance_id:
        return current["generation"], False
    if instance_id is None:
        registered = conn.execute("SELECT selfcheck_interval FROM verifier_workers WHERE worker_id=?",
                                  (worker_id,)).fetchone()
        return (current["generation"], True) if current and registered and registered[0] is not None else (None, False)
    generation = current["generation"] + 1 if current else 1
    inserted = conn.execute("""INSERT INTO verifier_worker_instances VALUES(?,?,?)
        ON CONFLICT(worker_id,instance_id) DO NOTHING""", (worker_id, instance_id, generation))
    if inserted.rowcount:
        # A paged heartbeat may take longer than one transaction to complete.
        conn.execute("""UPDATE verifier_workers SET selfcheck_interval=?,selfcheck_state=NULL,selfcheck_challenge=NULL,
            selfcheck_id=NULL,selfcheck_at=NULL,selfcheck_due_at=NULL,selfcheck_ok=NULL,selfcheck_result=NULL
            WHERE worker_id=?""", (interval, worker_id))
    return (generation, False) if inserted.rowcount else (current["generation"], True)


def worker_instance_can_claim(conn, worker_id, instance_id):
    if instance_id is not None and (not isinstance(instance_id, str) or not re.fullmatch(r"[a-f0-9]{32}", instance_id)):
        raise ValueError("invalid self-check instance ID")
    current = conn.execute("""SELECT instance_id FROM verifier_worker_instances
        WHERE worker_id=? AND EXISTS(SELECT 1 FROM verifier_workers
            WHERE worker_id=? AND selfcheck_interval IS NOT NULL)
        ORDER BY generation DESC LIMIT 1""", (worker_id, worker_id)).fetchone()
    return (current[0] if current else None) == instance_id


def instance_claim_denial(conn, worker_id, instance_id):
    if worker_instance_can_claim(conn, worker_id, instance_id):
        return None
    if instance_id is not None and not conn.execute("""SELECT 1 FROM verifier_worker_instances
            WHERE worker_id=? AND instance_id=?""", (worker_id, instance_id)).fetchone():
        return {"job": None, "health_status": "SELFCHECK_PENDING"}
    return {"job": None, "selfcheck_retired": True}


def current_challenge(challenge, plan, now):
    if challenge and challenge["environments"] == plan and challenge["expires_at"] > now:
        return challenge
    return None


def new_challenge(plan, now):
    return dict(id=secrets.token_hex(16), expires_at=now + SELFCHECK_CHALLENGE_SECONDS, environments=plan)


def matches_challenge(result, challenge, plan):
    return (result and challenge and secrets.compare_digest(result["id"], challenge["id"])
            and result["checks"].keys() == plan.keys()
            and all(valid_measurement(result["checks"][path], env) for path, env in plan.items()))


def legacy_handoff(conn, worker_id, now, result, plan, running, starting, required_paths):
    """Probe the replacement while the published legacy registration can still dispatch."""
    saved = conn.execute("SELECT challenge FROM verifier_legacy_handoffs WHERE worker_id=?", (worker_id,)).fetchone()
    challenge = current_challenge(json.loads(saved[0]) if saved else None, plan, now)
    if matches_challenge(result, challenge, plan):
        if all(result["checks"][path]["ok"] for path in required_paths):
            return challenge, None
        challenge = None
    if challenge is None or (starting and challenge["expires_at"] - now < SELFCHECK_START_WINDOW):
        challenge = new_challenge(plan, now)
    if starting or running == challenge["id"]:
        challenge["running"] = True
    conn.execute("""INSERT INTO verifier_legacy_handoffs(worker_id,challenge) VALUES(?,?)
        ON CONFLICT(worker_id) DO UPDATE SET challenge=excluded.challenge""", (worker_id, json.dumps(challenge)))
    return None, {"selfcheck_challenge": challenge, "selfcheck_confirmed": None}


def record_selfcheck(conn, worker_id, now, declaration, policy, plan, running, starting):
    worker = conn.execute("SELECT * FROM verifier_workers WHERE worker_id=?", (worker_id,)).fetchone()
    interval, result = declaration if declaration is not None else (worker["selfcheck_interval"], None)
    if interval is None:
        return {}, []
    state = json.loads(worker["selfcheck_state"] or "{}")
    state = {path: state[path] if state.get(path, {}).get("environment") == env else {"environment": env}
             for path, env in plan.items()}
    challenge = current_challenge(json.loads(worker["selfcheck_challenge"] or "null"), plan, now)
    if challenge and running == challenge["id"]:
        challenge["running"] = True
    events = []
    accepted = None
    if matches_challenge(result, challenge, plan):
        challenge = None
        accepted = result["id"]
        for path, check in result["checks"].items():
            previous = state[path]
            if check["ok"]:
                ok, due_at = True, now + interval + policy.selfcheck_grace_seconds
            elif previous.get("ok") and previous["due_at"] > now and previous["last"]["ok"]:
                ok, due_at = True, min(previous["due_at"], now + SELFCHECK_CONFIRM_SECONDS)
            else:
                ok, due_at = False, now
            if previous.get("ok") != ok and (not ok or previous.get("ok") is False):
                event = "SELFCHECK_RECOVERED" if ok else "SELFCHECK_FAILED"
                events.append(record_event(conn, worker_id, now, event, event, capability=path))
            state[path] = dict(environment=plan[path], ok=ok, due_at=due_at, at=now, last=check)
    if declaration is not None and (challenge is None or (
            starting and challenge["expires_at"] - now < SELFCHECK_START_WINDOW)):
        challenge = new_challenge(plan, now)
    if starting and challenge:
        challenge["running"] = True
    checks = {path: entry["last"] for path, entry in state.items() if "last" in entry}
    confirmed = (accepted or worker["selfcheck_id"]) if checks.keys() == plan.keys() and all(
        not entry["ok"] or entry["due_at"] > now for entry in state.values()) else None
    l1 = state["L1"]
    conn.execute("""UPDATE verifier_workers SET selfcheck_interval=?,selfcheck_state=?,selfcheck_challenge=?,
        selfcheck_at=?,selfcheck_due_at=?,selfcheck_ok=?,selfcheck_result=?,selfcheck_id=? WHERE worker_id=?""",
                 (interval, json.dumps(state), json.dumps(challenge) if challenge else None, l1.get("at"),
                  l1.get("due_at"), l1.get("ok"), json.dumps(checks) if checks else None, confirmed, worker_id))
    response = {"selfcheck_challenge": challenge, "selfcheck_confirmed": confirmed} if declaration is not None else {}
    if accepted:
        response["selfcheck_accepted"] = accepted
    return response, events


def valid_measurement(check, environment):
    """Prove the check ran in the environment the Host planned for.

    The Host compares the local environment identity and the toolchain the Worker
    reported in the probe against the heartbeat it planned from.  Image digests
    are gone: the Worker runs inside the deployment image, so the workspace (its
    Lean tree, Lockfile and resolved modules) is the identity that matters.
    A failed probe is recorded as a failure and only has to come from a
    consistent environment, never from one the Host did not plan for.
    """
    if not check["ok"]:
        return check["local_environment_id"] in (None, environment["environment_id"])
    if check["local_environment_id"] != environment["environment_id"]:
        return False
    if check["reported_toolchain"] is not None and check["reported_toolchain"] != environment["toolchain"]:
        return False
    return matching_lean_version(check["lean_version"], environment["toolchain"])


def matching_lean_version(actual, toolchain):
    pinned = re.search(rf"(?:^|:)v({LEAN_VERSION})$", toolchain or "")
    return bool(re.fullmatch(LEAN_VERSION, actual or "") and (pinned is None or actual == pinned[1]))


def assess_completions(conn, worker_id, now, policy):
    worker = conn.execute("""SELECT worker.env_streak,worker.cooldown_until,worker.cooldown_level,
        worker.health_reset_at,GREATEST(COALESCE(worker.cooldown_until,0),COALESCE(worker.manual_cooldown_until,0)) AS effective_cooldown
        FROM verifier_workers worker WHERE worker.worker_id=?""", (worker_id,)).fetchone()
    if worker["effective_cooldown"] > now:
        return None
    cutoff = max(now - policy.env_window_seconds, worker["health_reset_at"] or 0)
    samples, faults = conn.execute("""SELECT count(*),count(CASE WHEN execution_class='ENV_FAULT' THEN 1 END)
        FROM verification_attempts WHERE worker_id=? AND finished_at>=? AND completion_digest IS NOT NULL""",
        (worker_id, cutoff)).fetchone()
    streak = worker["env_streak"]
    if streak >= policy.env_streak:
        reason = "ENV_FAULT_STREAK"
    elif samples >= policy.env_min_samples and faults > samples * policy.env_fault_ratio:
        reason = "ENV_FAULT_RATIO"
    else:
        return None
    level = min(worker["cooldown_level"] + 1, math.ceil(math.log2(policy.cooldown_max_seconds)) + 1)
    until = now + min(policy.cooldown_max_seconds, policy.cooldown_min_seconds * (2 ** (level - 1)))
    conn.execute("""UPDATE verifier_workers SET cooldown_until=?,cooldown_reason=?,cooldown_level=?,cooldown_note=NULL
        WHERE worker_id=?""", (until, reason, level, worker_id))
    return record_event(conn, worker_id, now, "AUTO_COOLDOWN", reason, until=until,
                        previous_until=worker["cooldown_until"], streak=streak, samples=samples,
                        env_faults=faults, level=level)


def assess_identity_churn(conn, worker_id, member_id, now, policy):
    if member_id is None:
        return None
    prior = conn.execute("SELECT until, reset_at FROM verifier_member_cooldowns WHERE member_id=?",
                         (member_id,)).fetchone()
    until, reset_at = prior if prior else (None, None)
    if (until or 0) > now:
        return None
    cutoff = max(now - policy.env_window_seconds, reset_at or 0)
    # Established machines can fail independently. Count only newly registered IDs
    # that produced a fault without any successful job, in the same short window.
    identities = [row[0] for row in conn.execute("""SELECT DISTINCT a.worker_id
        FROM verification_attempts a JOIN verifier_worker_owners owner USING(worker_id)
        JOIN verifier_workers worker USING(worker_id)
        WHERE a.member_id=? AND a.finished_at>=? AND a.completion_digest IS NOT NULL
        AND a.execution_class='ENV_FAULT' AND owner.first_seen_at>=? AND worker.jobs_completed=0
        ORDER BY a.worker_id""", (member_id, cutoff, cutoff))]
    if len(identities) < 3 or worker_id not in identities:
        return None
    deadline = now + policy.cooldown_min_seconds
    reason = "WORKER_ID_CHURN"
    conn.execute("""INSERT INTO verifier_member_cooldowns(member_id,until,reason,reset_at,churn_since) VALUES(?,?,?,?,?)
        ON CONFLICT(member_id) DO UPDATE SET until=excluded.until,reason=excluded.reason,
            reset_at=excluded.reset_at,churn_since=excluded.churn_since""",
                 (member_id, deadline, reason, now, cutoff))
    return record_event(conn, worker_id, now, "AUTO_COOLDOWN", reason, until=deadline, previous_until=until,
                        scope="member", member_id=member_id, worker_ids=identities)
