"""Run on the trusted gateway beside the Host DB. Only public gap fields enter ProofMesh."""

from __future__ import annotations

import argparse
import hashlib
import json
import logging
import os
import re
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import closing, contextmanager
from email.utils import parsedate_to_datetime
from itertools import islice
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import urlencode

from . import goldbach_policy, goldbach_runtime as exploration
from .admission import deprecation_warning
from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled
from .db import ProofMeshDB
from .goldbach_host import (
    ErrorClass,
    GoldbachOutboxStore,
    GoldbachSyncStateStore,
    OutboxState,
    classify_external_error,
    list_priority_sync_tasks,
    make_idempotency_key,
)
from .goldbach_runtime import (
    GoldbachSyncRuntime,
    InvalidFrozenTemplate,
    authenticated_as,
    insert_task,
    latest_host_blocker,
    member_identifier,
    modules,
    root_template,
    task_identifier,
    verification_overlays,
    verification_priority,
)
from .http_transport import build_opener
from .import_gap import NoRedirect, normalize_goldbach_statement, public_gap
from .pg import DBError

DIRECTIONS = (
    "Identify a useful intermediate lemma for this frozen goal and check its Lean signature. Share evidence with the Prover.",
    "Look for a direct proof using the allowed imports. Record applicable declarations and a checked draft or concrete obstacle.",
)
PROVED = "GOLDBACH_PROVED"
STANDBY = exploration.GOLDBACH_STANDBY
SOLVED_EXTERNAL_STATUSES = frozenset({"proved", "resolved", "closed", "refuted"})
GRACE_EXTERNAL_STATUSES = frozenset({"grace_period", "answer_review"})
GRACE_PAUSED = """EXISTS (SELECT 1 FROM task_notes gp WHERE gp.task_id=t.task_id
    AND gp.author_role='host' AND gp.kind='goldbach_grace_period')"""
log = logging.getLogger(__name__)


class StatusUnavailable(ValueError):
    """The gateway could not read the local lease or query its official status."""


class RateLimited(StatusUnavailable):
    """The external Goldbach endpoint returned HTTP 429 with a retry deadline."""

    def __init__(self, retry_at: float):
        self.retry_at = float(retry_at)
        super().__init__(f"official task status rate-limited until Unix time {self.retry_at}")


def _parse_retry_after(headers, *, now: float, default_delay: float = 60.0) -> float:
    raw = (headers or {}).get("Retry-After", "")
    if isinstance(raw, str) and raw.isascii() and raw.isdigit():
        return now + float(raw)
    if isinstance(raw, str) and raw.strip():
        try:
            return max(now, parsedate_to_datetime(raw).timestamp())
        except (TypeError, ValueError, OverflowError, OSError):
            pass
    return now + default_delay


def official(tool, checkout, *args):
    result = subprocess.run(
        [sys.executable, str(tool), *args],
        cwd=checkout,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        timeout=120,
        check=False,
    )
    if result.returncode:
        # Classify the diagnostic locally. Only its status may enter the journal:
        # either output stream can contain private lease or submission fields.
        diagnostic = (result.stderr or result.stdout or b"").decode("utf-8", errors="replace")
        status = re.search(r"\bDesk (?:claim|submit|status) failed \(([45]\d{2})\)", diagnostic)
        code = int(status[1]) if status else None
        kind, _ = classify_external_error(ValueError(diagnostic), status_code=code)
        message = f"official {args[0]} failed (exit {result.returncode})"
        if code is not None:
            message += f" HTTP {code}"
        if kind == ErrorClass.RETRYABLE:
            raise StatusUnavailable(message)
        raise ValueError(message)
    return result.stdout


def official_task_status(key: str, *, proved: bool | None = None) -> dict:
    """Lightweight status lookup for a single Goldbach task without a full catalogue sweep."""
    url = "https://www.goldbach.tech/api/task?" + urlencode({"lemma": key})
    try:
        with build_opener(NoRedirect()).open(url, timeout=30) as response:
            detail = json.load(response)
    except HTTPError as exc:
        code = exc.code
        headers = exc.headers
        exc.close()
        if code == 429:
            raise RateLimited(_parse_retry_after(headers, now=time.time())) from exc
        raise StatusUnavailable(f"official task detail HTTP {code}") from exc
    except (OSError, ValueError) as exc:
        raise StatusUnavailable("official task detail unavailable") from exc
    if not isinstance(detail, dict) or detail.get("id") != key:
        raise ValueError("task detail identity mismatch")
    if proved is not None and detail.get("proved") is not proved:
        raise ValueError("task detail does not confirm the catalogue verdict")
    module = detail.get("module")
    if not module and isinstance(detail.get("file"), str):
        module = detail["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
    if not isinstance(module, str) or not isinstance(detail.get("statement"), str):
        raise ValueError("invalid official frozen target")  # noqa: TRY004
    statement = normalize_goldbach_statement(detail["statement"]).strip().replace("\r\n", "\n")
    status = str(detail.get("status") or "").strip().lower()
    target = {
        "id": key,
        "module": module,
        "statement": statement,
        "proved": detail.get("proved"),
        "resolved": bool(detail.get("resolved", False)),
        "refutation": bool(detail.get("refutation", False)),
        "claims_closed": bool(detail.get("claims_closed", False)),
        "grace_period": bool(detail.get("grace_period", False) or status == "grace_period"),
        "answer_review": bool(detail.get("answer_review", False) or status == "answer_review"),
        "status": status,
    }
    if detail.get("grace_ends_at") is not None:
        target["grace_ends_at"] = detail["grace_ends_at"]
    if detail.get("imports") is not None:
        target["imports"] = detail["imports"]
    return target


def official_target(key, *, proved):
    return official_task_status(key, proved=proved)


def _is_externally_solved(detail: dict) -> bool:
    return bool(
        detail.get("proved")
        or detail.get("resolved")
        or detail.get("refutation")
        or str(detail.get("status") or "").strip().lower() in SOLVED_EXTERNAL_STATUSES
    )


def _grace_pause_reason(detail: dict) -> str:
    status = str(detail.get("status") or "").strip().lower()
    if detail.get("grace_period") or status == "grace_period":
        return "grace_period"
    if detail.get("answer_review") or status == "answer_review":
        return "answer_review"
    if detail.get("claims_closed"):
        return "claims_closed"
    return ""


def _is_externally_open(detail: dict) -> bool:
    status = str(detail.get("status") or "").strip().lower()
    # Older detail replies used only the explicit boolean verdict.
    return status == "open" or (not status and detail.get("proved") is False)


def retire_proved_task(conn, key: str) -> bool:
    started = time.monotonic()
    # PostgreSQL rechecks the status after waiting for a concurrent retirement.
    prior = conn.execute(
        "SELECT status FROM tasks WHERE task_id=? AND status<>? FOR NO KEY UPDATE",
        (key, PROVED),
    ).fetchone()
    if prior is None:
        return False
    prior_status = prior["status"]
    now = time.time()
    conn.execute(
        """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        VALUES (?,?,'host','authoritative','goldbach_retired_from',?,?)""",
        (key, exploration.GATEWAY_AGENT, prior_status, now),
    )
    conn.execute("UPDATE tasks SET status=? WHERE task_id=?", (PROVED, key))
    conn.execute(
        """UPDATE contribution_sessions SET outcome=?,ended_at=?,
        active_seconds=GREATEST(0.0,last_activity_at-started_at) WHERE task_id=? AND outcome='ACTIVE'""",
        (PROVED, now, key),
    )
    conn.execute(
        """UPDATE nodes SET status='OPEN',claimed_by=NULL,lease_expires_at=NULL
        WHERE task_id=? AND status='LEASED'""",
        (key,),
    )
    conn.execute(
        """UPDATE nodes SET claimed_by=NULL,lease_expires_at=NULL
        WHERE task_id=? AND claimed_by ~ '^replan/' AND status!='LEASED'""",
        (key,),
    )
    exploration.stop_orders(conn, key, exploration.GATEWAY_AGENT, PROVED, "Proved on Goldbach")
    conn.execute("UPDATE replan_proposals SET status='SUPERSEDED' WHERE task_id=? AND status='PENDING'", (key,))
    conn.execute(
        """UPDATE certificate_jobs SET status='FAILED',diagnostic='Proved on Goldbach'
        WHERE task_id=? AND status IN ('QUEUED','CLAIMED')""",
        (key,),
    )
    if is_checkpoint_enabled():
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.task.transition",
            outcome="ok",
            elapsed_ms=(time.monotonic() - started) * 1000.0,
            task_id=key,
            before_state=prior_status,
            after_state=PROVED,
            detail={"op": "retire_proved_task"},
        )
    return True


def pause_grace_period_task(conn, key: str, *, reason: str = "grace_period") -> bool:
    """Pause local dispatch when an external Goldbach task enters grace period or closes claims.

    Preserves completed/merged proofs so an independent proof already produced in the
    grace window can still be submitted, while preventing new prover compute from
    being wasted on the task.
    """
    row = conn.execute("SELECT status FROM tasks WHERE task_id=?", (key,)).fetchone()
    if row is None or row["status"] == PROVED:
        return False
    now = time.time()
    already_grace = conn.execute(
        """SELECT 1 FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_grace_period' LIMIT 1""",
        (key,),
    ).fetchone()
    already_paused = conn.execute(
        """SELECT 1 FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_focus_paused' LIMIT 1""",
        (key,),
    ).fetchone()
    conn.execute(
        """DELETE FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_focus_selected'""",
        (key,),
    )
    changed = False
    if not already_grace:
        conn.execute(
            """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
            VALUES (?,?,'host','authoritative','goldbach_grace_period',?,?)""",
            (key, exploration.GATEWAY_AGENT, f"Goldbach task paused ({reason}).", now),
        )
        changed = True
    if not already_paused:
        conn.execute(
            """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
            VALUES (?,?,'host','authoritative','goldbach_focus_paused','Goldbach focus dispatch is paused.',?)""",
            (key, exploration.GATEWAY_AGENT, now),
        )
        changed = True
    if row["status"] == "ACTIVE":
        conn.execute("UPDATE tasks SET status=? WHERE task_id=?", (STANDBY, key))
        changed = True
    for order in conn.execute(
        f"""SELECT w.* FROM explorations w WHERE w.task_id=? AND {exploration.GATEWAY_ORDER}
        AND w.status IN ('OPEN','LEASED','BUDGET_EXHAUSTED')""",
        (key,),
    ).fetchall():
        exploration.finish_lease(conn, order)
        conn.execute(
            "UPDATE explorations SET status='FOCUS_PAUSED',expires_at=? WHERE work_id=?",
            (now, order["work_id"]),
        )
        changed = True
    if changed and is_checkpoint_enabled():
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.task.transition",
            outcome="ok",
            task_id=key,
            before_state=row["status"],
            after_state=STANDBY if row["status"] == "ACTIVE" else row["status"],
            detail={"op": "pause_grace_period_task", "reason": reason},
        )
    return changed


def reopen_grace_period_task(conn, key: str) -> bool:
    """Clear a grace-period pause when the external Goldbach task reopens without a verdict."""
    row = conn.execute("SELECT status FROM tasks WHERE task_id=?", (key,)).fetchone()
    if row is None or row["status"] == PROVED:
        return False
    deleted = conn.execute(
        """DELETE FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_grace_period'""",
        (key,),
    ).rowcount
    if not deleted:
        return False
    conn.execute(
        """DELETE FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_focus_paused'""",
        (key,),
    )
    if row["status"] == STANDBY:
        conn.execute("UPDATE tasks SET status='ACTIVE' WHERE task_id=?", (key,))
    conn.execute(
        f"""UPDATE explorations AS w SET status='OPEN' WHERE task_id=?
        AND {exploration.GATEWAY_ORDER} AND status='FOCUS_PAUSED'""",
        (key,),
    )
    if is_checkpoint_enabled():
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.task.transition",
            outcome="ok",
            task_id=key,
            before_state=row["status"],
            after_state="ACTIVE" if row["status"] == STANDBY else row["status"],
            detail={"op": "reopen_grace_period_task"},
        )
    return True


def reopen_task(conn, key):
    # Older sync builds could append a duplicate retirement with PROVED as its prior state.
    row = conn.execute(
        f"""SELECT t.status,t.merged_source IS NOT NULL AS merged,{exploration.GATEWAY_TASK} AS gateway_created,
        (SELECT content FROM task_notes WHERE task_id=t.task_id AND author_role='host'
         AND kind='goldbach_retired_from' AND content<>? ORDER BY note_id DESC LIMIT 1) AS prior_status
        FROM tasks t WHERE t.task_id=?""",
        (PROVED, key),
    ).fetchone()
    if row["status"] != PROVED:
        return row["status"]
    if row["prior_status"] is None:
        # Older gateways cleared both policy flags and marked their own directions STOPPED.
        # Make those directions reissuable if the administrator enables exploration again.
        conn.execute(
            f"""UPDATE explorations AS w SET status=? WHERE w.task_id=? AND w.status='STOPPED'
            AND {exploration.GATEWAY_ORDER}""",
            (PROVED, key),
        )
    status = row["prior_status"] or ("MERGED" if row["merged"] else "ACTIVE")
    if row["gateway_created"] and status == "ACTIVE":
        status = STANDBY  # Admission requires selection and a working official lease again.
    conn.execute("UPDATE tasks SET status=? WHERE task_id=?", (status, key))
    conn.execute(
        """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        VALUES (?,?,'host','authoritative','goldbach_reopened','Goldbach withdrew the proved verdict.',?)""",
        (key, exploration.GATEWAY_AGENT, time.time()),
    )
    if is_checkpoint_enabled():
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.task.transition",
            outcome="ok",
            task_id=key,
            before_state=PROVED,
            after_state=status,
            detail={"op": "reopen_task", "prior_status": row["prior_status"]},
        )
    return status


def activate(conn, service, key, gap, owner):
    task = conn.execute(
        f"""SELECT t.*, {exploration.GATEWAY_TASK} AS gateway_created, {GRACE_PAUSED} AS grace_paused
        FROM tasks t WHERE t.task_id=?""",
        (key,),
    ).fetchone()
    settings = conn.execute("SELECT enabled FROM exploration_settings WHERE task_id=?", (key,)).fetchone()
    if task and (
        task["status"] not in ("ACTIVE", STANDBY)
        or task["grace_paused"]
        or not (task["dispatch_enabled"] or (settings and settings["enabled"]))
    ):
        return False
    if gap is None:
        # An unreadable receipt can retain an existing focus, but cannot activate a new task.
        if not task or task["status"] != "ACTIVE" or task["backend"] != service.verifier.backend:
            return False
        selected = conn.execute(
            """SELECT 1 FROM task_notes WHERE task_id=? AND author_role='host'
            AND kind='goldbach_focus_selected' LIMIT 1""",
            (key,),
        ).fetchone()
        # Older gateways recorded creation and open orders but not explicit selection.
        return (
            selected is not None
            or task["gateway_created"]
            or conn.execute(
                f"""SELECT 1 FROM explorations w WHERE w.task_id=? AND {exploration.GATEWAY_ORDER}
                AND w.status IN ('OPEN','LEASED','BUDGET_EXHAUSTED') LIMIT 1""",
                (key,),
            ).fetchone()
            is not None
        )
    if task is None:
        imports = modules(gap["imports"], gap["module_name"], gap["imports"])
        service._validate_planners(conn, [owner])
        insert_task(
            conn,
            key,
            gap["module_name"],
            gap["frozen_statement"],
            imports,
            service.verifier.backend,
            imports,
            root="root_" + uuid.uuid4().hex,
            children=[],
            glue_proof=None,
            helpers="",
            shared_prelude="",
            owner_planner=owner,
            co_planners=[],
            priority=10,
            tags=[exploration.FALLBACK_TAG],
            dispatch_enabled=True,
            overlay_pins=gap.get("overlay_pins", {}),
        )
        conn.execute(
            """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
            VALUES (?,?,'host','authoritative','goldbach_created','Created by the Goldbach focus gateway.',?)""",
            (key, exploration.GATEWAY_AGENT, time.time()),
        )
        task = conn.execute("SELECT * FROM tasks WHERE task_id=?", (key,)).fetchone()
    if (
        task["module_name"] != gap["module_name"]
        or task["frozen_statement"] != gap["frozen_statement"]
        or task["backend"] != service.verifier.backend
    ):
        raise ValueError("local task and gateway lease disagree")
    conn.execute(
        "DELETE FROM task_notes WHERE task_id=? AND author_role='host' AND kind='goldbach_focus_paused'",
        (key,),
    )
    if task["status"] == STANDBY:
        conn.execute("UPDATE tasks SET status='ACTIVE' WHERE task_id=?", (key,))
    if not settings:
        if task["owner_planner"] is None:
            conn.execute("UPDATE tasks SET owner_planner=? WHERE task_id=?", (owner, key))
        service._validate_exploration_owner(conn, key)
        exploration.configure(conn, key, True)
    elif not settings["enabled"]:
        return True
    conn.execute(
        f"""UPDATE explorations AS w SET status='OPEN' WHERE task_id=?
        AND {exploration.GATEWAY_ORDER} AND status='FOCUS_PAUSED'""",
        (key,),
    )
    # Give each live leaf two distinct research questions once per frozen version.
    for node in conn.execute(
        """SELECT node_id,version FROM nodes WHERE task_id=?
            AND status IN ('OPEN','LEASED','NEEDS_REPLAN') ORDER BY seq""",
        (key,),
    ).fetchall():
        for direction in DIRECTIONS:
            issued = conn.execute(
                """INSERT INTO explorations(task_id,node_id,version,direction,delegated_by,planner_agent,
                operations,minutes,token_budget,created_at)
                SELECT ?,?,?,?,?,?,'[]',30,8000,? WHERE NOT EXISTS
                (SELECT 1 FROM explorations WHERE node_id=? AND version=? AND direction=? AND status!=?) RETURNING work_id""",
                (
                    key,
                    node["node_id"],
                    node["version"],
                    direction,
                    owner,
                    exploration.GATEWAY_AGENT,
                    time.time(),
                    node["node_id"],
                    node["version"],
                    direction,
                    PROVED,
                ),
            ).fetchone()
            if issued:
                conn.execute(
                    """INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,created_at)
                    VALUES (?,?,?,0,'goldbach_issued','Issued by the Goldbach focus gateway.',?)""",
                    (issued["work_id"], owner, exploration.GATEWAY_AGENT, time.time()),
                )
    return True


def _claim_attempt_scope(service, key: str) -> tuple[str, str]:
    with service.db.transaction(write=False) as conn:
        reopened = conn.execute(
            """SELECT note_id FROM task_notes WHERE task_id=? AND author_role='host'
            AND kind='goldbach_reopened' ORDER BY note_id DESC LIMIT 1""",
            (key,),
        ).fetchone()
    if reopened:
        return f"after-{reopened[0]}", f".after-{reopened[0]}"
    return "initial", ""


def _probe_remote_working_claim(tool, checkout, key: str) -> dict | None:
    try:
        receipt = json.loads(official(tool, checkout, "status", "--json"))
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
        return None
    if not isinstance(receipt, dict):
        return None
    if receipt.get("gap") == key and receipt.get("kind") == "prove" and receipt.get("state") == "working":
        return receipt
    return None


def _reconcile_claim_outbox(outbox: GoldbachOutboxStore, idem_key: str, *, state_name: str, receipt: dict, key: str) -> None:
    entry = outbox.get(idem_key)
    if entry is None:
        return
    current = entry["state"]
    remote_ref = str(receipt.get("submission_id") or receipt.get("lease_id") or key)
    if current in {OutboxState.DISPATCHING.value, OutboxState.FAILED_RETRYABLE.value}:
        if state_name == "working":
            outbox.record_remote_accepted(
                idem_key,
                remote_ref=remote_ref,
                recovered=(current == OutboxState.FAILED_RETRYABLE.value),
                reason="lease_working",
            )
            outbox.mark_reconciled(idem_key, remote_ref=remote_ref, reason="lease_verified")
        else:
            outbox.record_failure(idem_key, ValueError(f"official lease state {state_name}"))
    elif current == OutboxState.REMOTE_ACCEPTED.value and state_name == "working":
        outbox.mark_reconciled(idem_key, remote_ref=remote_ref, reason="lease_verified")


def gateway_gap(tool, key, checkout, service, *, claims_closed=False):
    try:
        paths = subprocess.run(
            ["git", "rev-parse", "--show-toplevel", "--absolute-git-dir"],
            cwd=checkout,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise StatusUnavailable("gateway checkout unavailable") from exc
    # Git emits filesystem paths, which can differ from the locale's text encoding.
    locations = [os.fsdecode(path) for path in paths.stdout.splitlines()]
    if len(locations) != 2 or Path(locations[0]).resolve() != checkout.resolve():
        raise StatusUnavailable("configured checkout is not the repository root")
    lease = Path(locations[1]) / "goldbach-lease.json"
    attempt_scope, legacy_suffix = _claim_attempt_scope(service, key)
    idem_key = make_idempotency_key("claim", key, attempt_scope=attempt_scope)
    outbox = GoldbachOutboxStore(service.db)
    try:
        lease.stat()
    except FileNotFoundError:
        if claims_closed:
            return None
        if lease.with_name("goldbach-claim-pending.json").exists():
            raise ValueError("official claim is pending recovery") from None
        # Read-only compatibility check for legacy claim markers; never write new disk markers.
        legacy_marker = lease.with_name("proofmesh-claim-" + key + legacy_suffix)
        if legacy_marker.exists():
            raise ValueError("gateway claim already attempted; inspect the official checkout") from None

        prior = outbox.get(idem_key)
        if prior is not None:
            prior_state = prior["state"]
            if prior_state == OutboxState.FAILED_TERMINAL.value:
                raise ValueError("gateway claim already attempted; inspect the official checkout") from None
            if prior_state in {
                OutboxState.DISPATCHING.value,
                OutboxState.FAILED_RETRYABLE.value,
                OutboxState.REMOTE_ACCEPTED.value,
            }:
                # Reconcile prior timeout or crash before risking a duplicate remote claim.
                working = _probe_remote_working_claim(tool, checkout, key)
                if working is not None:
                    detail = official_target(key, proved=False)
                    if prior_state != OutboxState.REMOTE_ACCEPTED.value:
                        outbox.record_remote_accepted(
                            idem_key,
                            remote_ref=str(working.get("submission_id") or working.get("lease_id") or key),
                            recovered=True,
                            reason="remote_status_confirmed",
                        )
                    if "imports" not in detail:
                        raise StatusUnavailable("recovered official lease missing imports") from None
                    outbox.mark_reconciled(idem_key, reason="reconciled_after_probe")
                    if _is_externally_solved(detail) or _grace_pause_reason(detail):
                        return None
                    return public_gap(detail)
                if prior_state == OutboxState.REMOTE_ACCEPTED.value:
                    raise StatusUnavailable("official lease accepted remotely; awaiting status confirmation") from None
                if prior_state == OutboxState.FAILED_RETRYABLE.value and time.time() < float(
                    prior.get("next_retry_at", 0.0)
                ):
                    raise StatusUnavailable("gateway claim retry deferred by backoff") from None
                if prior_state == OutboxState.DISPATCHING.value:
                    recovered_fail = outbox.record_failure(
                        idem_key,
                        TimeoutError("claim interrupted mid-dispatch"),
                        base_backoff=0.0,
                        max_backoff=0.0,
                        jitter_ratio=0.0,
                    )
                    if recovered_fail["state"] == OutboxState.FAILED_TERMINAL.value:
                        raise ValueError("gateway claim already attempted; inspect the official checkout") from None

        detail = official_target(key, proved=False)
        if _is_externally_solved(detail) or _grace_pause_reason(detail):
            return None
        # Older public details may omit imports; the working receipt supplies them after claim.
        check_focus_root(service, key, public_gap(detail) if "imports" in detail else None)
        # Another client may have created or finished the task during lookup or compilation.
        with service.db.transaction(write=False) as conn:
            local = conn.execute(
                """SELECT t.module_name,t.frozen_statement,t.backend,t.status,t.dispatch_enabled,
                s.enabled AS research_enabled FROM tasks t LEFT JOIN exploration_settings s USING(task_id)
                WHERE t.task_id=?""",
                (key,),
            ).fetchone()
        if local:
            if local["status"] not in ("ACTIVE", STANDBY) or not (
                local["dispatch_enabled"] or local["research_enabled"]
            ):
                return None
            if (
                local["backend"] != service.verifier.backend
                or detail["module"] != local["module_name"]
                or detail["statement"] != local["frozen_statement"]
            ):
                raise ValueError("official target or backend differs from local frozen contract") from None

        # Persist outbox intent in PG runtime_settings before dispatching the external mutation.
        outbox.enqueue_intent(
            "claim",
            key,
            attempt_scope=attempt_scope,
            payload={"problem": "goldbach"},
        )
        entry, acquired = outbox.begin_dispatch(idem_key, reason="official_claim")
        if not acquired:
            if entry["state"] == OutboxState.FAILED_TERMINAL.value:
                raise ValueError("gateway claim already attempted; inspect the official checkout") from None
            raise StatusUnavailable("gateway claim already in progress or deferred by backoff") from None
        try:
            official(tool, checkout, "claim", key, "--problem", "goldbach")
        except (TimeoutError, subprocess.TimeoutExpired, OSError, StatusUnavailable) as exc:
            outbox.record_failure(idem_key, exc)
            raise
        except (ValueError, KeyError, subprocess.SubprocessError) as exc:
            outbox.record_failure(idem_key, exc)
            raise
    except OSError as exc:
        raise StatusUnavailable("local lease file unavailable") from exc
    try:
        state = json.loads(lease.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise StatusUnavailable("local lease file unavailable") from exc
    if not isinstance(state, dict):
        raise StatusUnavailable("invalid local lease structure")
    if state.get("kind", "prove") != "prove" or state.get("problem", "goldbach") != "goldbach":
        raise ValueError("checkout holds a different official lease")
    gap = state.get("gap")
    if not isinstance(gap, dict) or not isinstance(gap.get("id"), str):
        raise StatusUnavailable("invalid local lease structure")
    if gap["id"] != key:
        raise ValueError("checkout holds a different official lease")
    try:
        receipt = json.loads(official(tool, checkout, "status", "--json"))
        state_name = receipt["state"]
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError) as exc:
        raise StatusUnavailable("official lease status unavailable") from exc
    if receipt.get("gap") != key or receipt.get("kind") != "prove":
        raise ValueError("official lease status does not match target")
    _reconcile_claim_outbox(outbox, idem_key, state_name=state_name, receipt=receipt, key=key)
    return public_gap(gap) if state_name == "working" else None


def pause_unselected(conn, selected):
    # Commit membership alongside task and order transitions, including proof-only Planner tasks.
    previous = {
        row[0]
        for row in conn.execute(
            """SELECT task_id FROM task_notes
        WHERE author_role='host' AND kind='goldbach_focus_selected'"""
        )
    }
    conn.executemany(
        """DELETE FROM task_notes WHERE task_id=? AND author_role='host'
        AND kind='goldbach_focus_selected'""",
        ((key,) for key in previous.difference(selected)),
    )
    conn.executemany(
        """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
        VALUES (?,?,'host','authoritative','goldbach_focus_selected','Selected for Goldbach focus.',?)""",
        ((key, exploration.GATEWAY_AGENT, time.time()) for key in set(selected) - previous),
    )
    for row in conn.execute(
        f"""SELECT t.task_id,t.status,{exploration.GATEWAY_PAUSED} AS paused
            FROM tasks t WHERE t.status!=? AND {exploration.GATEWAY_TASK}""",
        (PROVED,),
    ).fetchall():
        key = row["task_id"]
        if key in selected:
            continue
        # Persist the pause separately: finishing an existing lease may set status to MERGED.
        if not row["paused"]:
            conn.execute(
                """INSERT INTO task_notes(task_id,author_member,author_role,authority,kind,content,created_at)
                VALUES (?,?,'host','authoritative','goldbach_focus_paused','Goldbach focus dispatch is paused.',?)""",
                (key, exploration.GATEWAY_AGENT, time.time()),
            )
        if row["status"] == "ACTIVE":
            conn.execute("UPDATE tasks SET status=? WHERE task_id=?", (STANDBY, key))
    for row in conn.execute(
        f"""SELECT w.* FROM explorations w WHERE {exploration.GATEWAY_ORDER}
            AND w.status IN ('OPEN','LEASED','BUDGET_EXHAUSTED')"""
    ).fetchall():
        if row["task_id"] not in selected:
            exploration.finish_lease(conn, row)
            conn.execute(
                "UPDATE explorations SET status='FOCUS_PAUSED',expires_at=? WHERE work_id=?",
                (time.time(), row["work_id"]),
            )


def check_focus_root(service, key, gap=None):
    with service.db.transaction(write=False) as conn:
        root = conn.execute(
            "SELECT node_id,status FROM nodes WHERE task_id=? AND parent_node_id IS NULL",
            (key,),
        ).fetchone()
        if root:
            if root["status"] not in ("OPEN", "NEEDS_REPLAN"):
                return None
            if root["status"] == "NEEDS_REPLAN":
                # Honour the Host's current rejection even if this gateway cached a successful check.
                note = latest_host_blocker(conn, root["node_id"])
                if note and note.startswith(f"frozen template {root['node_id']}:"):
                    raise InvalidFrozenTemplate(note)
            node = service._node(conn, root["node_id"])
        elif gap is not None:
            imports = modules(gap["imports"], gap["module_name"], gap["imports"])
            node = root_template(key, gap["module_name"], gap["frozen_statement"], imports, imports)
            node["overlay_pins"] = service.verifier.module_pins(conn, imports)
        else:
            return None
        with verification_overlays(node["overlay_pins"]):
            environment_error = service.verifier.template_environment_error(conn, node["imports"])
    if environment_error:
        raise StatusUnavailable(environment_error)
    try:
        with verification_priority(int(node.get("task_priority") or 0)):
            service._check_template(node)
    except InvalidFrozenTemplate:
        raise
    except ValueError as exc:
        raise StatusUnavailable(str(exc)) from exc
    return node["overlay_pins"]


def focus_candidates(service, tool, targets, catalogue, local, errors, unconfirmed):
    for key, checkout in targets:
        task = local.get(key)
        if task and (
            task["status"] not in ("ACTIVE", STANDBY)
            or task["grace_paused"]
            or not (task["dispatch_enabled"] or task["research_enabled"])
        ):
            continue
        if task and task["backend"] != service.verifier.backend:
            errors.append(f"{key}: local task backend differs from gateway backend")
            continue
        gap = None
        if key not in unconfirmed:
            entry = catalogue.get(key)
            if entry is None or _is_externally_solved(entry) or _grace_pause_reason(entry):
                continue
            try:
                gap = gateway_gap(tool, key, checkout, service, claims_closed=entry.get("claims_closed", False))
            except (StatusUnavailable, TimeoutError, subprocess.TimeoutExpired) as exc:
                errors.append(f"{key}: {exc}")
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
                errors.append(f"{key}: {exc}")
                continue
            else:
                if gap is None:  # The official lease is no longer working.
                    continue
        try:
            pins = check_focus_root(service, key, gap)
            if gap is not None:
                gap = {**gap, "overlay_pins": pins or {}}
        except StatusUnavailable as exc:
            errors.append(f"{key}: {exc}")
            gap = None  # Only a previously selected task may retain its slot.
        except (ValueError, KeyError) as exc:
            errors.append(f"{key}: {exc}")
            continue
        yield key, gap


def apply_focus(service, candidates, limit, owner, errors):
    selected = {}
    # Fail on an unregistered owner before any candidate is consumed: an external
    # official claim spent on a candidate that local validation then rejects is a
    # lost seat. Minimal duck-typed services (tests) may not carry a validator.
    validate_planners = getattr(service, "_validate_planners", None)
    if validate_planners is not None:
        with service.db.transaction(write=False) as conn:
            validate_planners(conn, [owner])
    while True:
        # Only probe enough official checkouts to fill the unoccupied slots, outside the write lock.
        selected.update(islice(candidates, limit - len(selected)))
        with service.db.transaction() as conn:
            conn.execute("SAVEPOINT focus_activation")
            for key, gap in selected.items():
                try:
                    if activate(conn, service, key, gap, owner):
                        continue
                except (ValueError, KeyError) as exc:
                    errors.append(f"{key}: {exc}")
                # A candidate changed or failed validation. Discard provisional writes before
                # fetching the next receipt, keeping every existing worker's lease intact.
                conn.execute("ROLLBACK TO focus_activation")
                break
            else:
                pause_unselected(conn, selected)
                return list(selected)
        del selected[key]


def reconcile(service, config, *, include_diagnostics: bool = False, now: float | None = None):
    sync_started = time.monotonic()
    owner = member_identifier(config["owner"])
    limit = exploration.integer(config.get("focus_limit", 3), "focus_limit", 100)
    targets = [(task_identifier(t["id"]), Path(t["checkout"]).resolve()) for t in config["targets"]]
    if len({key for key, _ in targets}) != len(targets) or len({path for _, path in targets}) != len(targets):
        raise ValueError("each target needs its own ID and checkout")
    errors = []
    try:
        goldbach_policy.publish_pool(service.db, limit, [key for key, _ in targets])
        policy = goldbach_policy.snapshot(service.db, default_limit=limit)["value"]
    except (DBError, OSError, ValueError, TypeError, KeyError) as exc:
        policy = None
        errors.append(f"Goldbach focus configuration unavailable: {exc}")
    if policy is not None and not policy["enabled"]:
        with authenticated_as("admin", owner), service.db.transaction() as conn:
            pause_unselected(conn, {})
    tool = Path(config["tool"]).resolve(strict=True)
    snapshot = json.loads(official(tool, tool.parent, "catalogue-status", "--problem", "goldbach"))
    catalogue = {}
    for gap in snapshot["gaps"]:
        if type(gap["proved"]) is not bool or gap["id"] in catalogue:
            raise ValueError("invalid official catalogue")
        catalogue[gap["id"]] = gap
    with service.db.transaction(write=False) as conn:
        local = {
            r["task_id"]: dict(r)
            for r in conn.execute(
                f"""SELECT t.task_id,t.module_name,t.frozen_statement,t.backend,t.status,t.dispatch_enabled,
                   s.enabled AS research_enabled,{GRACE_PAUSED} AS grace_paused
               FROM tasks t LEFT JOIN exploration_settings s USING(task_id)"""
            )
        }
    retired, focused = [], []
    unconfirmed = set()
    with authenticated_as("admin", owner):
        for key, task in local.items():
            entry = catalogue.get(key)
            if entry is None:
                continue
            # Older catalogue rows only carry the proved bit. Confirm transitions
            # against current detail and revisit tasks with an existing grace pause.
            catalogue_solved = _is_externally_solved(entry)
            if catalogue_solved == (task["status"] == PROVED) and (
                catalogue_solved or not (task["grace_paused"] or _grace_pause_reason(entry))
            ):
                continue
            try:
                detail = official_target(key, proved=entry["proved"])
                if (detail["module"], detail["statement"]) != (task["module_name"], task["frozen_statement"]):
                    raise ValueError("official target differs from local frozen contract")
                solved = _is_externally_solved(detail)
                if catalogue_solved and not solved:
                    raise ValueError("task detail does not confirm the catalogue verdict")
                pause_reason = _grace_pause_reason(detail)
                with service.db.transaction() as conn:
                    if solved:
                        if retire_proved_task(conn, key):
                            retired.append(key)
                        task["status"] = PROVED
                    elif pause_reason:
                        task["status"] = reopen_task(conn, key)
                        pause_grace_period_task(conn, key, reason=pause_reason)
                        task["grace_paused"] = True
                    elif _is_externally_open(detail) and not _grace_pause_reason(entry):
                        task["status"] = reopen_task(conn, key)
                        if task["grace_paused"] and policy is not None and policy["enabled"]:
                            if reopen_grace_period_task(conn, key):
                                task["status"] = conn.execute(
                                    "SELECT status FROM tasks WHERE task_id=?", (key,)
                                ).fetchone()["status"]
                                task["grace_paused"] = False
            except StatusUnavailable as exc:
                unconfirmed.add(key)
                errors.append(f"{key}: {exc}")
            except (ValueError, KeyError) as exc:
                errors.append(f"{key}: {exc}")
        if policy is not None and policy["enabled"]:
            if policy["mode"] == "manual":
                by_id = dict(targets)
                targets = [(key, by_id[key]) for key in policy["task_ids"] if key in by_id]
            candidates = focus_candidates(service, tool, targets, catalogue, local, errors, unconfirmed)
            focused = apply_focus(service, candidates, policy["focus_limit"], owner, errors)
    try:
        GoldbachSyncStateStore(service.db).record_sync_run("full", retirements=len(retired), now=now)
    except (DBError, OSError, ValueError):
        pass
    report = {"focused": focused, "retired": retired, "errors": errors}
    if include_diagnostics:
        report["tier"] = "full"
        report["outbox"] = GoldbachOutboxStore(service.db).metrics()
    if is_checkpoint_enabled():
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.sync.full.done",
            outcome="error" if errors else "ok",
            elapsed_ms=(time.monotonic() - sync_started) * 1000.0,
            detail={
                "focused_count": len(focused),
                "retired_count": len(retired),
                "errors_count": len(errors),
                "policy_enabled": bool(policy["enabled"]) if policy is not None else None,
            },
        )
    return report


def reconcile_priority(
    service,
    config=None,
    *,
    max_tasks: int = 32,
    min_interval: float = 0.0,
    now: float | None = None,
) -> dict:
    """Lightweight high-frequency status sync for priority and currently leased Goldbach tasks.

    Runs targeted single-task lookups without triggering a full catalogue sweep,
    keeps discovery strictly read-only, respects PG-persisted rate-limit deadlines,
    and immediately pauses grace-period tasks or retires externally solved tasks.
    """
    prio_started = time.monotonic()
    stamp = time.time() if now is None else float(now)
    owner = member_identifier(config["owner"]) if isinstance(config, dict) and config.get("owner") else "goldbach-gateway"
    sync_state = GoldbachSyncStateStore(service.db)
    state_view = sync_state.snapshot()
    if state_view["retry_after"] > stamp:
        return {
            "tier": "priority",
            "checked": [],
            "retired": [],
            "paused": [],
            "reopened": [],
            "deferred": True,
            "errors": [],
            "outbox": GoldbachOutboxStore(service.db).metrics(),
        }
    if min_interval > 0 and stamp - state_view["last_priority_sync_at"] < min_interval:
        return {
            "tier": "priority",
            "checked": [],
            "retired": [],
            "paused": [],
            "reopened": [],
            "deferred": False,
            "errors": [],
            "outbox": GoldbachOutboxStore(service.db).metrics(),
        }

    with service.db.transaction(write=False) as conn:
        priority_tasks = list_priority_sync_tasks(conn, now=stamp, limit=max_tasks)

    checked, retired, paused, reopened, errors = [], [], [], [], []
    deferred = False
    with authenticated_as("admin", owner):
        for task in priority_tasks:
            key = task["task_id"]
            try:
                detail = official_task_status(key)
            except RateLimited as exc:
                sync_state.set_retry_after(exc.retry_at)
                errors.append(f"{key}: {exc}")
                deferred = True
                break
            except (StatusUnavailable, ValueError, KeyError) as exc:
                errors.append(f"{key}: {exc}")
                continue
            checked.append(key)
            if (detail["module"], detail["statement"]) != (task["module_name"], task["frozen_statement"]):
                errors.append(f"{key}: official target differs from local frozen contract")
                continue
            if _is_externally_solved(detail):
                with service.db.transaction() as conn:
                    if retire_proved_task(conn, key):
                        retired.append(key)
            else:
                reason = _grace_pause_reason(detail)
                if reason:
                    with service.db.transaction() as conn:
                        if pause_grace_period_task(conn, key, reason=reason):
                            paused.append(key)
                elif task["grace_paused"] and _is_externally_open(detail):
                    with service.db.transaction() as conn:
                        policy, _ = goldbach_policy.read_setting(conn, "policy", {})
                        if (
                            isinstance(policy, dict)
                            and policy.get("enabled", True) is True
                            and reopen_grace_period_task(conn, key)
                        ):
                            reopened.append(key)
    if not deferred and state_view["retry_after"] > 0:
        sync_state.clear_retry_after()
    sync_state.record_sync_run(
        "priority",
        checked=len(checked),
        grace_pauses=len(paused),
        retirements=len(retired),
        now=stamp,
    )
    if is_checkpoint_enabled():
        prio_flags = []
        if len(priority_tasks) >= max_tasks:
            prio_flags.append("priority_limit_32_saturated")
        if deferred:
            prio_flags.append("priority_rate_limited")
        emit_checkpoint(
            service="goldbach-sync",
            layer="sync",
            flow="goldbach_sync",
            stage="gb.sync.priority.done",
            outcome="conflict" if deferred else ("error" if errors else "ok"),
            elapsed_ms=(time.monotonic() - prio_started) * 1000.0,
            anomaly_flags=prio_flags,
            detail={
                "candidate_count": len(priority_tasks),
                "max_tasks": max_tasks,
                "checked_count": len(checked),
                "retired_count": len(retired),
                "paused_count": len(paused),
                "reopened_count": len(reopened),
                "deferred": deferred,
                "errors_count": len(errors),
            },
        )
    return {
        "tier": "priority",
        "checked": checked,
        "retired": retired,
        "paused": paused,
        "reopened": reopened,
        "deferred": deferred,
        "errors": errors,
        "outbox": GoldbachOutboxStore(service.db).metrics(),
    }


def run_two_tier_tick(
    service,
    config,
    *,
    full_interval: float = 300.0,
    priority_interval: float = 15.0,
    max_priority_tasks: int = 32,
    now: float | None = None,
) -> dict:
    """Execute whichever sync tier is due: full routine sync or lightweight priority sync."""
    stamp = time.time() if now is None else float(now)
    sync_state = GoldbachSyncStateStore(service.db)
    state_view = sync_state.snapshot()
    if state_view["retry_after"] > stamp:
        return {"tier": "deferred", "retry_after": state_view["retry_after"], "errors": []}
    if sync_state.should_run_tier("full", full_interval, now=stamp):
        return reconcile(service, config, include_diagnostics=True, now=stamp)
    if sync_state.should_run_tier("priority", priority_interval, now=stamp):
        return reconcile_priority(service, config, max_tasks=max_priority_tasks, now=stamp)
    return {"tier": "idle", "errors": []}


@contextmanager
def gateway_lock(database):
    # Serialize snapshots across timer invocations and gateway restarts on the Linux Host.
    import fcntl

    key = hashlib.sha256(str(database).encode("utf-8")).hexdigest()[:16]
    lock_path = Path(tempfile.gettempdir()) / f"proofmesh-goldbach-sync-{key}.lock"
    with lock_path.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def selected_backend(args):
    """Return the verifier backend for one gateway run.

    BRK-6: ``--dev-mock`` is the only way to enable the mock backend.  The old
    ``--backend`` flag is still accepted so an existing gateway unit keeps
    starting, but its value is inert and warns once per process.
    """
    if getattr(args, "backend", None) is not None:
        deprecation_warning("goldbach-sync:backend-flag",
                            "--backend no longer selects a verifier backend: the value is ignored. "
                            "Pass --dev-mock to run the mock backend (development and CI only)")
    return "mock" if args.dev_mock else "lean"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--database-url", "--db", dest="db", default=None)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--dev-mock", action="store_true",
                        help="run the mock verifier backend instead of Lean (development and CI only)")
    # BRK-6: accepted for one release so an existing unit does not exit 2; inert.
    parser.add_argument("--backend", help=argparse.SUPPRESS)
    parser.add_argument("--mode", choices=("full", "priority", "two-tier"), default="full")
    parser.add_argument("--interval", type=int, help="repeat every N seconds (minimum 60 for full sync)")
    parser.add_argument("--priority-interval", type=int, default=15, help="priority lightweight sync interval (minimum 5)")
    args = parser.parse_args(argv)
    if args.interval is not None and args.interval < (60 if args.mode == "full" else 5):
        parser.error("--interval must be at least 60" if args.mode == "full" else "--interval must be at least 5")
    if args.priority_interval < 5:
        parser.error("--priority-interval must be at least 5")
    backend = selected_backend(args)
    with closing(ProofMeshDB(args.db)) as db:
        from .executor import local_verifier

        service = GoldbachSyncRuntime(db, local_verifier(backend))
        while True:
            try:
                config = json.loads(args.config.read_text())
                with gateway_lock(args.db):
                    if args.mode == "priority":
                        report = reconcile_priority(service, config)
                    elif args.mode == "two-tier":
                        full_interval = float(args.interval or 300)
                        report = run_two_tier_tick(
                            service,
                            config,
                            full_interval=full_interval,
                            priority_interval=float(args.priority_interval),
                        )
                    else:
                        report = reconcile(service, config)
                print(json.dumps(report, ensure_ascii=False), flush=True)
                if not args.interval and report["errors"]:
                    raise SystemExit(1)
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as exc:
                if not args.interval:
                    parser.exit(1, f"Goldbach synchronization failed: {exc}\n")
                log.error("Goldbach synchronization failed: %s", exc)
            if not args.interval:
                return
            sleep_for = args.priority_interval if args.mode == "two-tier" else args.interval
            time.sleep(sleep_for)


if __name__ == "__main__":
    main()
