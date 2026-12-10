"""Comprehensive tests for #286 Task 2 (P2): Goldbach sync state machine, PG outbox, and two-tier sync."""

from __future__ import annotations

import copy
import io
import json
import os
import random
import secrets
import subprocess
import threading
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace
from urllib.error import HTTPError

import pytest

from proofmesh import goldbach_gateway as gw
from proofmesh import goldbach_host as host
from proofmesh import goldbach_sync as sync
from proofmesh.import_gap import public_gap

_HAS_PG = bool(os.getenv("PROOFMESH_DATABASE_URL") or os.getenv("DATABASE_URL"))
GAP = {
    "id": "L-v286-demo",
    "module": "Conjectures.Demo.OutboxGap",
    "file": "lean/Conjectures/Demo/OutboxGap.lean",
    "imports": [],
    "statement": "True",
    "depth": 2,
}


class _Row(dict):
    """Minimal PGRow-compatible dict supporting both key and positional lookup."""

    def __init__(self, pairs):
        super().__init__(pairs)
        self._values = tuple(v for _, v in pairs)

    def __getitem__(self, key):
        if isinstance(key, int):
            return self._values[key]
        return super().__getitem__(key)


class _Cursor:
    def __init__(self, rows=None, rowcount=0):
        self._rows = list(rows or [])
        self.rowcount = rowcount

    def fetchone(self):
        return self._rows[0] if self._rows else None

    def fetchall(self):
        return list(self._rows)

    def __iter__(self):
        return iter(self._rows)


class FakePgBlackboardDB:
    """In-process PG-compatible CAS store for runtime_settings and core Goldbach sync tables.

    Enforces exact optimistic-locking CAS version semantics on ``runtime_settings``
    (zero local disk files) so unit and fault-injection tests run cleanly both with
    and without an external PostgreSQL daemon.
    """

    def __init__(self):
        self._lock = threading.RLock()
        self.runtime_settings: dict[str, tuple[str, int]] = {}
        self.tasks: dict[str, dict] = {}
        self.nodes: dict[str, dict] = {}
        self.explorations: dict[int, dict] = {}
        self.exploration_settings: dict[str, dict] = {}
        self.task_notes: list[dict] = []
        self.next_note_id = 1
        self.inject_stale_once: set[str] = set()
        self.write_tx_count = 0
        self.read_tx_count = 0

    def seed_task(
        self,
        task_id: str,
        *,
        module_name: str = "Conjectures.Demo.OutboxGap",
        frozen_statement: str = "True",
        backend: str = "mock",
        status: str = "ACTIVE",
        priority: int = 10,
        dispatch_enabled: int = 1,
        tags: list[str] | None = None,
        leased_node: bool = False,
        leased_exploration: bool = False,
        focused: bool = False,
        lease_expires_at: float | None = None,
    ):
        self.tasks[task_id] = {
            "task_id": task_id,
            "module_name": module_name,
            "frozen_statement": frozen_statement,
            "backend": backend,
            "status": status,
            "dispatch_enabled": dispatch_enabled,
            "priority": priority,
            "tags": json.dumps(tags or []),
            "merged_source": None,
            "owner_planner": "operator",
        }
        node_id = f"root_{task_id}"
        self.nodes[node_id] = {
            "node_id": node_id,
            "task_id": task_id,
            "parent_node_id": None,
            "status": "LEASED" if leased_node else "OPEN",
            "claimed_by": "bob" if leased_node else None,
            "lease_expires_at": lease_expires_at,
            "version": 1,
        }
        if leased_exploration:
            work_id = len(self.explorations) + 1
            self.exploration_settings[task_id] = {"task_id": task_id, "enabled": 1}
            self.explorations[work_id] = {
                "work_id": work_id,
                "task_id": task_id,
                "node_id": node_id,
                "status": "LEASED",
                "planner_agent": sync.exploration.GATEWAY_AGENT,
                "delegated_by": "operator",
                "expires_at": lease_expires_at,
            }
        if focused:
            self.task_notes.append({
                "note_id": self.next_note_id,
                "task_id": task_id,
                "author_member": sync.exploration.GATEWAY_AGENT,
                "author_role": "host",
                "authority": "authoritative",
                "kind": "goldbach_focus_selected",
                "content": "Selected for Goldbach focus.",
                "created_at": 1.0,
            })
            self.next_note_id += 1

    @contextmanager
    def transaction(self, write: bool = True):
        with self._lock:
            if write:
                self.write_tx_count += 1
                snapshot = (
                    copy.deepcopy(self.runtime_settings),
                    copy.deepcopy(self.tasks),
                    copy.deepcopy(self.nodes),
                    copy.deepcopy(self.explorations),
                    copy.deepcopy(self.exploration_settings),
                    copy.deepcopy(self.task_notes),
                    self.next_note_id,
                )
            else:
                self.read_tx_count += 1
                snapshot = None
            try:
                yield _FakePgConn(self, write=write)
            except BaseException:
                if write and snapshot is not None:
                    (
                        self.runtime_settings,
                        self.tasks,
                        self.nodes,
                        self.explorations,
                        self.exploration_settings,
                        self.task_notes,
                        self.next_note_id,
                    ) = snapshot
                raise


class _FakePgConn:
    def __init__(self, db: FakePgBlackboardDB, *, write: bool):
        self.db = db
        self.write = write

    def execute(self, sql: str, params=None):
        norm = " ".join(sql.split())
        low = norm.lower()
        args = tuple(params or ())

        if low.startswith("select value,version from runtime_settings where name="):
            row = self.db.runtime_settings.get(args[0])
            return _Cursor([_Row([("value", row[0]), ("version", row[1])])] if row else [], 1 if row else 0)
        if low.startswith("update runtime_settings set value="):
            if not self.write:
                raise PermissionError("read-only transaction")
            value, name, expected_version = args
            if name in self.db.inject_stale_once:
                self.db.inject_stale_once.remove(name)
                return _Cursor([], 0)
            current = self.db.runtime_settings.get(name)
            if current is None or current[1] != expected_version:
                return _Cursor([], 0)
            self.db.runtime_settings[name] = (value, expected_version + 1)
            return _Cursor([], 1)
        if low.startswith("insert into runtime_settings"):
            if not self.write:
                raise PermissionError("read-only transaction")
            name, value = args
            if name in self.db.inject_stale_once:
                self.db.inject_stale_once.remove(name)
                return _Cursor([], 0)
            if name in self.db.runtime_settings:
                return _Cursor([], 0)
            self.db.runtime_settings[name] = (value, 1)
            return _Cursor([], 1)

        if "from tasks t left join exploration_settings s on s.task_id = t.task_id" in low and "leased_nodes" in low:
            stamp_n, stamp_e, prio_threshold, limit = args
            rows = []
            for task in self.db.tasks.values():
                tid = task["task_id"]
                if not tid.startswith("L-") or task["status"] not in {
                    "ACTIVE",
                    "GOLDBACH_STANDBY",
                    "MERGED",
                    "PREFLIGHT_PASSED",
                }:
                    continue
                leased_nodes = sum(
                    1
                    for n in self.db.nodes.values()
                    if n["task_id"] == tid
                    and n["status"] == "LEASED"
                    and (n["lease_expires_at"] is None or n["lease_expires_at"] > stamp_n)
                )
                leased_exp = sum(
                    1
                    for w in self.db.explorations.values()
                    if w["task_id"] == tid
                    and w["status"] == "LEASED"
                    and (w["expires_at"] is None or w["expires_at"] > stamp_e)
                )
                focused = any(
                    n["task_id"] == tid and n["author_role"] == "host" and n["kind"] == "goldbach_focus_selected"
                    for n in self.db.task_notes
                )
                grace_paused = any(
                    n["task_id"] == tid and n["author_role"] == "host" and n["kind"] == "goldbach_grace_period"
                    for n in self.db.task_notes
                )
                if not (
                    leased_nodes > 0
                    or leased_exp > 0
                    or focused
                    or grace_paused
                    or (task["priority"] >= prio_threshold and task["status"] in {"ACTIVE", "GOLDBACH_STANDBY"})
                ):
                    continue
                research_enabled = int((self.db.exploration_settings.get(tid) or {}).get("enabled", 0))
                rows.append(
                    _Row([
                        ("task_id", tid),
                        ("module_name", task["module_name"]),
                        ("frozen_statement", task["frozen_statement"]),
                        ("backend", task["backend"]),
                        ("status", task["status"]),
                        ("dispatch_enabled", task["dispatch_enabled"]),
                        ("priority", task["priority"]),
                        ("tags", task["tags"]),
                        ("research_enabled", research_enabled),
                        ("leased_nodes", leased_nodes),
                        ("leased_explorations", leased_exp),
                        ("focused", focused),
                        ("grace_paused", grace_paused),
                    ])
                )
            rows.sort(
                key=lambda r: (
                    -(r["leased_nodes"] + r["leased_explorations"]),
                    -int(r["focused"]),
                    -r["priority"],
                    r["task_id"],
                )
            )
            return _Cursor(rows[:limit], len(rows[:limit]))

        if low.startswith("select note_id from task_notes where task_id=") and "goldbach_reopened" in low:
            matches = [
                n
                for n in self.db.task_notes
                if n["task_id"] == args[0] and n["author_role"] == "host" and n["kind"] == "goldbach_reopened"
            ]
            matches.sort(key=lambda n: n["note_id"], reverse=True)
            return _Cursor([_Row([("note_id", matches[0]["note_id"])])] if matches else [])

        if low.startswith("select t.module_name,t.frozen_statement,t.backend,t.status,t.dispatch_enabled"):
            task = self.db.tasks.get(args[0])
            if not task:
                return _Cursor([])
            research = int((self.db.exploration_settings.get(args[0]) or {}).get("enabled", 0))
            return _Cursor([
                _Row([
                    ("module_name", task["module_name"]),
                    ("frozen_statement", task["frozen_statement"]),
                    ("backend", task["backend"]),
                    ("status", task["status"]),
                    ("dispatch_enabled", task["dispatch_enabled"]),
                    ("research_enabled", research),
                ])
            ])

        if low.startswith("select node_id,status from nodes where task_id="):
            matches = [n for n in self.db.nodes.values() if n["task_id"] == args[0] and n["parent_node_id"] is None]
            return _Cursor(
                [_Row([("node_id", matches[0]["node_id"]), ("status", matches[0]["status"])])] if matches else []
            )

        if low.startswith("select status from tasks where task_id="):
            task = self.db.tasks.get(args[0])
            return _Cursor([_Row([("status", task["status"])])] if task else [])

        if low.startswith("select 1 from task_notes where task_id=") and "goldbach_grace_period" in low:
            found = any(
                n["task_id"] == args[0] and n["author_role"] == "host" and n["kind"] == "goldbach_grace_period"
                for n in self.db.task_notes
            )
            return _Cursor([_Row([("one", 1)])] if found else [])

        if low.startswith("select 1 from task_notes where task_id=") and "goldbach_focus_paused" in low:
            found = any(
                n["task_id"] == args[0] and n["author_role"] == "host" and n["kind"] == "goldbach_focus_paused"
                for n in self.db.task_notes
            )
            return _Cursor([_Row([("one", 1)])] if found else [])

        if low.startswith("delete from task_notes where task_id="):
            if not self.write:
                raise PermissionError("read-only transaction")
            tid = args[0]
            before = len(self.db.task_notes)
            if "goldbach_focus_selected" in low:
                kind_set = {"goldbach_focus_selected"}
            elif "goldbach_grace_period" in low:
                kind_set = {"goldbach_grace_period"}
            elif "goldbach_focus_paused" in low:
                kind_set = {"goldbach_focus_paused"}
            else:
                kind_set = set()
            self.db.task_notes = [
                n for n in self.db.task_notes if not (n["task_id"] == tid and n["author_role"] == "host" and n["kind"] in kind_set)
            ]
            return _Cursor([], before - len(self.db.task_notes))

        if low.startswith("insert into task_notes") and "goldbach_retired_from" in low:
            member, now, tid = args
            task = self.db.tasks.get(tid)
            if task:
                self.db.task_notes.append({
                    "note_id": self.db.next_note_id,
                    "task_id": tid,
                    "author_member": member,
                    "author_role": "host",
                    "authority": "authoritative",
                    "kind": "goldbach_retired_from",
                    "content": task["status"],
                    "created_at": now,
                })
                self.db.next_note_id += 1
            return _Cursor([], 1 if task else 0)

        if low.startswith("insert into task_notes") and "goldbach_grace_period" in low:
            tid, member, content, now = args
            self.db.task_notes.append({
                "note_id": self.db.next_note_id,
                "task_id": tid,
                "author_member": member,
                "author_role": "host",
                "authority": "authoritative",
                "kind": "goldbach_grace_period",
                "content": content,
                "created_at": now,
            })
            self.db.next_note_id += 1
            return _Cursor([], 1)

        if low.startswith("insert into task_notes") and "goldbach_focus_paused" in low:
            tid, member, now = args
            self.db.task_notes.append({
                "note_id": self.db.next_note_id,
                "task_id": tid,
                "author_member": member,
                "author_role": "host",
                "authority": "authoritative",
                "kind": "goldbach_focus_paused",
                "content": "Goldbach focus dispatch is paused.",
                "created_at": now,
            })
            self.db.next_note_id += 1
            return _Cursor([], 1)

        if low.startswith("update tasks set status="):
            if not self.write:
                raise PermissionError("read-only transaction")
            if len(args) == 2:
                status, tid = args
            else:
                status = "ACTIVE"
                tid = args[0]
            if tid in self.db.tasks:
                self.db.tasks[tid]["status"] = status
                return _Cursor([], 1)
            return _Cursor([], 0)

        if low.startswith("update nodes set status='open'"):
            tid = args[0]
            count = 0
            for node in self.db.nodes.values():
                if node["task_id"] == tid and node["status"] == "LEASED":
                    node["status"] = "OPEN"
                    node["claimed_by"] = None
                    node["lease_expires_at"] = None
                    count += 1
            return _Cursor([], count)

        if low.startswith("select w.* from explorations w where w.task_id="):
            tid = args[0]
            rows = [
                _Row(list(w.items()))
                for w in self.db.explorations.values()
                if w["task_id"] == tid and w["status"] in {"OPEN", "LEASED", "BUDGET_EXHAUSTED"}
            ]
            return _Cursor(rows, len(rows))

        if low.startswith("update explorations set status='focus_paused'"):
            expires_at, work_id = args
            if work_id in self.db.explorations:
                self.db.explorations[work_id]["status"] = "FOCUS_PAUSED"
                self.db.explorations[work_id]["expires_at"] = expires_at
                return _Cursor([], 1)
            return _Cursor([], 0)

        if low.startswith("update explorations as w set status='open'"):
            tid = args[0]
            count = 0
            for w in self.db.explorations.values():
                if w["task_id"] == tid and w["status"] == "FOCUS_PAUSED":
                    w["status"] = "OPEN"
                    count += 1
            return _Cursor([], count)

        if low.startswith(("update contribution_sessions", "update nodes set claimed_by=null", "update replan_proposals", "update certificate_jobs")):
            return _Cursor([], 0)

        raise AssertionError(f"unexpected SQL in FakePgBlackboardDB: {norm}")


def _git(repo, *args):
    return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()


# ---------------------------------------------------------------------------
# 1. Explicit state machine legal vs illegal transitions
# ---------------------------------------------------------------------------


def test_outbox_state_machine_legal_and_illegal_transitions():
    all_states = list(host.OutboxState)
    for src in all_states:
        allowed = host.OUTBOX_TRANSITIONS[src]
        for dst in all_states:
            if dst in allowed:
                assert host.validate_outbox_transition(src, dst) is dst
                assert host.validate_outbox_transition(src.value, dst.value) is dst
            else:
                with pytest.raises(host.IllegalStateTransition):
                    host.validate_outbox_transition(src, dst)

    # Explicit critical illegal jumps must never be permitted.
    for illegal_src, illegal_dst in [
        (host.OutboxState.PENDING, host.OutboxState.RECONCILED),
        (host.OutboxState.PENDING, host.OutboxState.REMOTE_ACCEPTED),
        (host.OutboxState.DISPATCHING, host.OutboxState.PENDING),
        (host.OutboxState.DISPATCHING, host.OutboxState.RECONCILED),
        (host.OutboxState.REMOTE_ACCEPTED, host.OutboxState.DISPATCHING),
        (host.OutboxState.REMOTE_ACCEPTED, host.OutboxState.PENDING),
        (host.OutboxState.REMOTE_ACCEPTED, host.OutboxState.FAILED_RETRYABLE),
        (host.OutboxState.RECONCILED, host.OutboxState.PENDING),
        (host.OutboxState.RECONCILED, host.OutboxState.DISPATCHING),
        (host.OutboxState.FAILED_TERMINAL, host.OutboxState.PENDING),
        (host.OutboxState.FAILED_TERMINAL, host.OutboxState.DISPATCHING),
        ("UNKNOWN", host.OutboxState.PENDING),
        (host.OutboxState.PENDING, "UNKNOWN"),
    ]:
        with pytest.raises(host.IllegalStateTransition):
            host.validate_outbox_transition(illegal_src, illegal_dst)


def test_outbox_store_rejects_illegal_state_jumps_in_pg():
    db = FakePgBlackboardDB()
    store = host.GoldbachOutboxStore(db)
    entry, created = store.enqueue_intent("submit", "L-demo-1", artifact_sha256="abc123", now=100.0)
    assert created and entry["state"] == host.OutboxState.PENDING.value
    key = entry["idempotency_key"]

    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.RECONCILED, now=101.0)
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.REMOTE_ACCEPTED, now=101.0)

    store.transition(key, host.OutboxState.DISPATCHING, bump_attempt=True, now=102.0)
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.RECONCILED, now=103.0)
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.PENDING, now=103.0)

    store.record_remote_accepted(key, remote_ref="sub-1", now=104.0)
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.DISPATCHING, now=105.0)
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.FAILED_RETRYABLE, now=105.0)

    reconciled = store.mark_reconciled(key, now=106.0)
    assert reconciled["state"] == host.OutboxState.RECONCILED.value
    with pytest.raises(host.IllegalStateTransition):
        store.transition(key, host.OutboxState.FAILED_TERMINAL, now=107.0)


def test_gateway_job_state_machine_enforces_legal_transitions(tmp_path):
    db = FakePgBlackboardDB()
    backend = gw.PgGatewayStateBackend(db)
    backend.save_catalogue({GAP["id"]: {"inactive": False, "gap": GAP, "root": "root", "problem": "goldbach"}})
    args = SimpleNamespace(state=tmp_path, repo=tmp_path, db=db, token="tok")
    gateway = gw.Gateway(args)

    # Illegal first jump directly to submitted or accepted.
    with pytest.raises(host.IllegalStateTransition):
        gateway.record(GAP["id"], state="submitted")
    with pytest.raises(host.IllegalStateTransition):
        gateway.record(GAP["id"], state="accepted")

    # Legal lifecycle progression.
    gateway.record(GAP["id"], state="claiming", account="Team", attempt=0, version=0, submission_id="", published_sha="")
    gateway.record(GAP["id"], state="claimed")
    with pytest.raises(host.IllegalStateTransition):
        gateway.record(GAP["id"], state="accepted")
    gateway.record(GAP["id"], state="submitting", version=1)
    gateway.record(GAP["id"], state="submitted", submission_id="sub-1")
    gateway.record(GAP["id"], state="accepted", published_sha="a" * 40)

    # Terminal state rejects rollback to submitting/claiming.
    with pytest.raises(host.IllegalStateTransition):
        gateway.record(GAP["id"], state="submitting")
    with pytest.raises(host.IllegalStateTransition):
        gateway.record(GAP["id"], state="claiming")
    # Zero JSON sidecar files created on disk in PG-backed mode.
    assert list(tmp_path.rglob("*.json")) == []


# ---------------------------------------------------------------------------
# 2. Fault-injection: remote accepts, then TimeoutError / crash before local commit
# ---------------------------------------------------------------------------


def test_fault_injection_submit_timeout_after_remote_accept_reconciles_without_duplicate(tmp_path):
    db = FakePgBlackboardDB()
    remote_ledger: dict[str, dict] = {}
    dispatch_calls: list[str] = []
    local_commits: list[str] = []

    def flaky_dispatch(entry):
        dispatch_calls.append(entry["submission_uuid"])
        # Remote main site accepts the submission BEFORE network times out on response.
        remote_ledger[entry["submission_uuid"]] = {"receipt_id": "remote-rcpt-42", "accepted": True}
        raise TimeoutError("read timed out waiting for HTTP response")

    def probe_remote(entry):
        hit = remote_ledger.get(entry["submission_uuid"])
        if hit and hit["accepted"]:
            return host.RemoteProbeResult(accepted=True, remote_ref=hit["receipt_id"])
        return host.RemoteProbeResult(accepted=False)

    def local_commit(entry):
        local_commits.append(entry["remote_ref"])

    # Tick 1: dispatch accepts remotely then raises TimeoutError before local commit.
    reconciler_before_crash = host.OutboxReconciler(
        host.GoldbachOutboxStore(db),
        base_backoff=5.0,
        jitter_ratio=0.0,
    )
    entry1, status1 = reconciler_before_crash.execute(
        action="submit",
        task_id="L-timeout-submit",
        artifact_sha256="sha256-proof-v1",
        dispatch=flaky_dispatch,
        probe_remote=probe_remote,
        local_commit=local_commit,
        now=1000.0,
    )
    assert status1 == "deferred"
    assert entry1["state"] == host.OutboxState.FAILED_RETRYABLE.value
    assert entry1["next_retry_at"] == 1005.0
    assert local_commits == []
    assert len(dispatch_calls) == 1

    # Simulate process restart: fresh store + reconciler reading ONLY PG runtime_settings.
    reconciler_after_restart = host.OutboxReconciler(host.GoldbachOutboxStore(db))
    entry2, status2 = reconciler_after_restart.execute(
        action="submit",
        task_id="L-timeout-submit",
        artifact_sha256="sha256-proof-v1",
        dispatch=lambda _e: pytest.fail("must not double-submit after remote already accepted"),
        probe_remote=probe_remote,
        local_commit=local_commit,
        now=1001.0,  # Even before backoff expires, reconciliation probe recovers immediately!
    )
    assert status2 == "reconciled"
    assert entry2["state"] == host.OutboxState.RECONCILED.value
    assert entry2["submission_uuid"] == entry1["submission_uuid"]
    assert entry2["remote_ref"] == "remote-rcpt-42"
    assert len(dispatch_calls) == 1
    assert local_commits == ["remote-rcpt-42"]

    metrics = host.GoldbachOutboxStore(db).metrics()
    assert metrics["by_state"]["RECONCILED"] == 1
    assert metrics["stats"]["reconciled_from_recovery"] == 1
    assert metrics["stats"]["duplicate_suppressed"] == 1
    assert list(tmp_path.rglob("*.json")) == []


def test_fault_injection_crash_mid_dispatch_and_after_remote_accepted():
    db = FakePgBlackboardDB()
    remote_claims: list[str] = []
    local_accounting: list[str] = []

    # Case A: Hard process crash (SystemExit) during DISPATCHING after remote accepted claim.
    def crash_during_claim(entry):
        remote_claims.append(entry["submission_uuid"])
        raise SystemExit("simulated SIGKILL mid-claim")

    reconciler1 = host.OutboxReconciler(host.GoldbachOutboxStore(db))
    with pytest.raises(SystemExit):
        reconciler1.execute(
            action="claim",
            task_id="L-crash-claim",
            attempt_scope="initial",
            dispatch=crash_during_claim,
            local_commit=lambda e: local_accounting.append(e["remote_ref"]),
            now=2000.0,
        )
    stuck_key = host.make_idempotency_key("claim", "L-crash-claim", attempt_scope="initial")
    assert host.GoldbachOutboxStore(db).get(stuck_key)["state"] == host.OutboxState.DISPATCHING.value

    # Restarted process probes remote, detects claim already active, advances without re-claiming.
    reconciler2 = host.OutboxReconciler(host.GoldbachOutboxStore(db))
    entry, outcome = reconciler2.execute(
        action="claim",
        task_id="L-crash-claim",
        attempt_scope="initial",
        dispatch=lambda _e: pytest.fail("must not double-claim after crash"),
        probe_remote=lambda e: host.RemoteProbeResult(
            accepted=(e["submission_uuid"] in remote_claims),
            remote_ref="lease-99",
        ),
        local_commit=lambda e: local_accounting.append(e["remote_ref"]),
        now=2005.0,
    )
    assert outcome == "reconciled"
    assert entry["state"] == host.OutboxState.RECONCILED.value
    assert len(remote_claims) == 1
    assert local_accounting == ["lease-99"]

    # Case B: Crash inside local_commit AFTER REMOTE_ACCEPTED was persisted.
    dispatch_count = 0

    def dispatch_ok(_entry):
        nonlocal dispatch_count
        dispatch_count += 1
        return "prog-7"

    def crash_on_first_commit(entry):
        if len(local_accounting) == 1:
            raise SystemExit("crash after remote accepted before local commit")
        local_accounting.append(entry["remote_ref"])

    with pytest.raises(SystemExit):
        reconciler2.execute(
            action="report_progress",
            task_id="L-crash-claim",
            artifact_sha256="prog-sha-1",
            dispatch=dispatch_ok,
            local_commit=crash_on_first_commit,
            now=2010.0,
        )
    prog_key = host.make_idempotency_key("report_progress", "L-crash-claim", artifact_sha256="prog-sha-1")
    assert host.GoldbachOutboxStore(db).get(prog_key)["state"] == host.OutboxState.REMOTE_ACCEPTED.value

    entry_b, outcome_b = host.OutboxReconciler(host.GoldbachOutboxStore(db)).execute(
        action="report_progress",
        task_id="L-crash-claim",
        artifact_sha256="prog-sha-1",
        dispatch=lambda _e: pytest.fail("must not re-dispatch REMOTE_ACCEPTED entry"),
        probe_remote=lambda _e: pytest.fail("must not re-probe REMOTE_ACCEPTED entry"),
        local_commit=lambda e: local_accounting.append(e["remote_ref"]),
        now=2012.0,
    )
    assert outcome_b == "reconciled"
    assert entry_b["state"] == host.OutboxState.RECONCILED.value
    assert dispatch_count == 1
    assert local_accounting == ["lease-99", "prog-7"]


def test_goldbach_sync_gateway_gap_claim_timeout_reconciles_zero_disk_marker(tmp_path, monkeypatch):
    checkout = tmp_path / "L-sync-timeout"
    subprocess.run(["git", "init", "-q", str(checkout)], check=True)
    db = FakePgBlackboardDB()
    verifier = SimpleNamespace(
        backend="mock",
        module_pins=lambda conn, imports: {},
        template_environment_error=lambda conn, imports: None,
    )
    svc = SimpleNamespace(db=db, verifier=verifier, _check_template=lambda node: None)
    key = "L-sync-timeout"
    target_detail = {"id": key, "module": "Conjectures.Demo.SyncTimeout", "statement": "True", "imports": ["Mathlib"]}

    calls = []
    remote_claimed = False

    def fake_official(tool, cwd, action, *args):
        nonlocal remote_claimed
        calls.append(action)
        if action == "claim":
            remote_claimed = True
            raise TimeoutError("claim response timed out after remote accepted")
        assert action == "status"
        return json.dumps({"gap": key, "kind": "prove", "state": "working" if remote_claimed else "idle"})

    monkeypatch.setattr(sync, "official", fake_official)
    monkeypatch.setattr(sync, "official_target", lambda k, *, proved: target_detail)

    # First attempt: claim accepted remotely, then TimeoutError before local lease saved.
    with pytest.raises(TimeoutError):
        sync.gateway_gap(Path(__file__), key, checkout, svc)
    assert calls == ["claim"]
    idem_key = host.make_idempotency_key("claim", key, attempt_scope="initial")
    assert host.GoldbachOutboxStore(db).get(idem_key)["state"] == host.OutboxState.FAILED_RETRYABLE.value
    # Zero local disk claim marker or JSON sidecar files created!
    assert not (checkout / ".git" / f"proofmesh-claim-{key}").exists()
    assert list(tmp_path.rglob("*.json")) == []

    # Second tick: probes remote status -> confirms working lease -> reconciles with ZERO duplicate claim!
    result = sync.gateway_gap(Path(__file__), key, checkout, svc)
    assert result == public_gap(target_detail)
    assert calls == ["claim", "status"]
    entry = host.GoldbachOutboxStore(db).get(idem_key)
    assert entry["state"] == host.OutboxState.RECONCILED.value
    assert host.GoldbachOutboxStore(db).metrics()["stats"]["reconciled_from_recovery"] == 1
    assert list(tmp_path.rglob("*.json")) == []


def test_pg_gateway_submit_timeout_after_remote_accept_reconciles_zero_json_sidecars(tmp_path, monkeypatch):
    official_repo = tmp_path / "official"
    official_repo.mkdir()
    _git(official_repo, "init", "-q", "-b", "main")
    _git(official_repo, "config", "user.name", "Test")
    _git(official_repo, "config", "user.email", "test@example.invalid")
    (official_repo / "tools").mkdir()
    (official_repo / "tools/goldbach.py").write_text("# fixture\n", encoding="utf-8")
    _git(official_repo, "add", "tools")
    _git(official_repo, "commit", "-qm", "init")
    monkeypatch.setattr(gw, "UPSTREAM", official_repo.as_uri())

    state_dir = tmp_path / "gateway-state"
    state_dir.mkdir()
    db = FakePgBlackboardDB()
    backend = gw.PgGatewayStateBackend(db)
    ident = GAP["id"]
    backend.save_catalogue({ident: {"gap": GAP, "root": "root", "problem": "goldbach", "inactive": False}})

    task = {
        **gw.contract(GAP),
        "account": "Team",
        "mode": "before_submit",
        "root": "root",
        "source": "theorem demo : True := by trivial\n",
        "progress": True,
        "backend": "lean",
        "merge_version": 1,
    }
    remote = {"gap": ident, "kind": "prove", "handle": "Team", "state": "working", "submission_id": ""}
    claims, uploads, reports = [], [], []

    def fake_host(_args, endpoint, payload=None):
        if endpoint == gw.API:
            return {"account": "Team", "mode": "before_submit", "candidates": [ident]}
        if endpoint.startswith(gw.API + "/" + ident):
            return {**task, "submit_format": "source"}
        if endpoint.endswith("/credits"):
            return {"primary_model": "model", "primary_harness": "other"}
        assert endpoint == gw.API + "/report"
        reports.append(host.gateway_report(payload))
        return {"ok": True}

    def fake_official(repo, argv, env=None, *, certificate=None):
        lease = repo / ".git/goldbach-lease.json"
        if argv[0] == "claim":
            claims.append(env["login"])
            _git(repo, "switch", "-qc", "proof")
            gw.save(lease, {"handle": env["login"], "branch": "proof", "gap": GAP})
            return ""
        if argv == ["submit", "--help"]:
            return "--harness {other}"
        if argv[0] == "submit":
            uploads.append((repo / GAP["file"]).read_text(encoding="utf-8"))
            head = _git(repo, "rev-parse", "HEAD")
            gw.save(lease, {**gw.read(lease), "requested": {"uploaded": True, "head": head, "submission_id": "sub-99"}})
            remote.update(state="submitted", submission_id="sub-99")
            # Simulate network timeout AFTER remote already accepted upload!
            raise TimeoutError("socket timeout after remote submit accepted")
        assert argv == ["status", "--json"]
        return json.dumps(remote)

    monkeypatch.setattr(gw, "request_json", fake_host)
    monkeypatch.setattr(gw, "account_env", lambda _r, account: {"login": account})
    monkeypatch.setattr(gw, "official", fake_official)

    args = SimpleNamespace(state=state_dir, repo=official_repo, db=db, token=secrets.token_urlsafe())
    # Cycle 1: claim succeeds, submit accepted remotely then raises TimeoutError before local record("submitted").
    gw.Gateway(args).cycle()
    assert claims == ["Team"]
    assert len(uploads) == 1
    assert backend.read_jobs()[ident]["state"] == "submitting"
    submit_key = backend.read_jobs()[ident]["outbox_key"]
    assert host.GoldbachOutboxStore(db).get(submit_key)["state"] == host.OutboxState.FAILED_RETRYABLE.value

    # Cycle 2 (fresh Gateway process): remote accepted -> reconciles cleanly with ZERO duplicate submit!
    remote.update(state="accepted", published_sha="b" * 40)
    gw.Gateway(args).cycle()
    assert claims == ["Team"]
    assert len(uploads) == 1
    assert backend.read_jobs()[ident]["state"] == "accepted"
    assert host.GoldbachOutboxStore(db).get(submit_key)["state"] == host.OutboxState.RECONCILED.value
    assert host.GoldbachOutboxStore(db).metrics()["stats"]["reconciled_from_recovery"] == 1
    assert reports[-1]["outbox"]["by_state"]["RECONCILED"] == 2

    # Assert ZERO local JSON sidecar files exist under state_dir (checkout is cleaned on accepted too!).
    assert list(state_dir.rglob("*.json")) == []


def test_pg_gateway_report_progress_and_release_timeout_recovery(tmp_path):
    db = FakePgBlackboardDB()
    backend = gw.PgGatewayStateBackend(db)
    ident = GAP["id"]
    backend.save_catalogue({ident: {"gap": GAP, "root": "root", "problem": "goldbach", "inactive": False}})
    backend.save_jobs({
        ident: {
            "state": "claimed",
            "attempt": 0,
            "account": "Team",
            "version": 0,
            "submission_id": "",
            "published_sha": "",
            "updated": 100.0,
        }
    })
    args = SimpleNamespace(state=tmp_path, repo=tmp_path, db=db, token="tok")
    gateway = gw.Gateway(args, base_backoff=5.0, jitter_ratio=0.0)

    # report_progress timeout recovery
    progress_seen = set()
    progress_calls = 0

    def flaky_progress(entry):
        nonlocal progress_calls
        progress_calls += 1
        progress_seen.add(entry["submission_uuid"])
        raise TimeoutError("progress webhook timeout")

    e1, s1 = gateway.report_progress(
        ident,
        progress_digest="prog-digest-1",
        dispatch=flaky_progress,
        detail="2/4 subgoals verified",
        now=500.0,
    )
    assert s1 == "deferred" and e1["state"] == host.OutboxState.FAILED_RETRYABLE.value
    e2, s2 = gateway.report_progress(
        ident,
        progress_digest="prog-digest-1",
        dispatch=lambda _e: pytest.fail("must not re-send accepted progress"),
        probe_remote=lambda e: host.RemoteProbeResult(
            accepted=(e["submission_uuid"] in progress_seen),
            remote_ref="prog-ok",
        ),
        now=501.0,
    )
    assert s2 == "reconciled" and e2["submission_uuid"] == e1["submission_uuid"] and progress_calls == 1

    # release_lease timeout recovery
    release_calls = 0
    released_remote = False

    def flaky_release(_entry):
        nonlocal release_calls, released_remote
        release_calls += 1
        released_remote = True
        raise TimeoutError("release timeout after server released lease")

    r1, rs1 = gateway.release_lease(ident, reason="grace_period", dispatch=flaky_release, now=600.0)
    assert rs1 == "deferred" and gateway.jobs[ident]["state"] == "claimed"
    r2, rs2 = gateway.release_lease(
        ident,
        reason="grace_period",
        dispatch=lambda _e: pytest.fail("must not double-release"),
        probe_remote=lambda _e: host.RemoteProbeResult(accepted=released_remote, remote_ref="released"),
        now=601.0,
    )
    assert rs2 == "reconciled"
    assert r2["submission_uuid"] == r1["submission_uuid"]
    assert release_calls == 1
    assert gateway.jobs[ident]["state"] == "released"
    assert list(tmp_path.rglob("*.json")) == []


# ---------------------------------------------------------------------------
# 3. Duplicate-intent suppression & concurrent CAS safety
# ---------------------------------------------------------------------------


def test_duplicate_intent_suppression_reuses_uuid_under_concurrency_and_cas_retry():
    db = FakePgBlackboardDB()
    db.inject_stale_once.add(host.OUTBOX_SETTING_NAME)
    store = host.GoldbachOutboxStore(db)
    dispatches = []
    dispatch_lock = threading.Lock()
    barrier = threading.Barrier(6)

    def worker(_idx):
        barrier.wait(timeout=5)
        reconciler = host.OutboxReconciler(host.GoldbachOutboxStore(db))
        return reconciler.execute(
            action="submit",
            task_id="L-dup-1",
            artifact_sha256="same-kproof-sha256",
            dispatch=lambda e: _record_dispatch(e["submission_uuid"]),
            now=3000.0,
        )

    def _record_dispatch(sub_uuid):
        with dispatch_lock:
            dispatches.append(sub_uuid)
        return f"rcpt-{sub_uuid[:8]}"

    with ThreadPoolExecutor(max_workers=6) as pool:
        results = list(pool.map(worker, range(6)))

    uuids = {entry["submission_uuid"] for entry, _ in results}
    assert len(uuids) == 1
    assert len(dispatches) == 1
    # Final call after completion is also suppressed and returns RECONCILED with same UUID.
    final_entry, final_status = host.OutboxReconciler(store).execute(
        action="submit",
        task_id="L-dup-1",
        artifact_sha256="same-kproof-sha256",
        dispatch=lambda _e: pytest.fail("duplicate dispatch must never happen"),
        now=3005.0,
    )
    assert final_status == "reconciled"
    assert final_entry["submission_uuid"] == next(iter(uuids))
    assert store.metrics()["stats"]["duplicate_suppressed"] >= 6


# ---------------------------------------------------------------------------
# 4. Retry backoff + jitter vs terminal failure dead-lettering
# ---------------------------------------------------------------------------


def test_retry_backoff_with_jitter_and_budget_exhaustion():
    rng = random.Random(42)
    delays = [host.compute_backoff_delay(attempt, base_seconds=2.0, max_seconds=10.0, jitter_ratio=0.25, rng=rng) for attempt in (1, 2, 3, 4, 10)]
    assert 1.5 <= delays[0] <= 2.5
    assert 3.0 <= delays[1] <= 5.0
    assert 6.0 <= delays[2] <= 10.0
    assert 7.5 <= delays[3] <= 10.0
    assert delays[4] <= 10.0

    db = FakePgBlackboardDB()
    store = host.GoldbachOutboxStore(db)
    reconciler = host.OutboxReconciler(store, base_backoff=4.0, max_backoff=16.0, jitter_ratio=0.0)
    seen_uuids = []

    def fail_503(entry):
        seen_uuids.append(entry["submission_uuid"])
        raise HTTPError("https://www.goldbach.tech/api/submit", 503, "Service Unavailable", {}, None)

    e1, s1 = reconciler.execute(action="submit", task_id="L-retry-1", artifact_sha256="a1", dispatch=fail_503, max_attempts=3, now=100.0)
    assert s1 == "deferred" and e1["state"] == host.OutboxState.FAILED_RETRYABLE.value
    assert e1["attempts"] == 1 and e1["next_retry_at"] == 104.0

    # Calling before next_retry_at does NOT dispatch.
    e_early, s_early = reconciler.execute(action="submit", task_id="L-retry-1", artifact_sha256="a1", dispatch=fail_503, max_attempts=3, now=103.9)
    assert s_early == "deferred" and len(seen_uuids) == 1 and e_early["attempts"] == 1

    # Attempt 2 after backoff elapsed: delay doubles to 8.0s (next_retry_at = 112.0).
    e2, s2 = reconciler.execute(action="submit", task_id="L-retry-1", artifact_sha256="a1", dispatch=fail_503, max_attempts=3, now=104.0)
    assert s2 == "deferred" and e2["attempts"] == 2 and e2["next_retry_at"] == 112.0

    # Attempt 3 hits max_attempts=3 -> dead-lettered as FAILED_TERMINAL.
    e3, s3 = reconciler.execute(action="submit", task_id="L-retry-1", artifact_sha256="a1", dispatch=fail_503, max_attempts=3, now=112.0)
    assert s3 == "terminal" and e3["state"] == host.OutboxState.FAILED_TERMINAL.value
    assert e3["attempts"] == 3
    assert len(set(seen_uuids)) == 1 and len(seen_uuids) == 3

    # Subsequent tick never dispatches a dead-lettered entry.
    e4, s4 = reconciler.execute(
        action="submit",
        task_id="L-retry-1",
        artifact_sha256="a1",
        dispatch=lambda _e: pytest.fail("must not retry dead-lettered entry"),
        max_attempts=3,
        now=999.0,
    )
    assert s4 == "terminal" and e4["state"] == host.OutboxState.FAILED_TERMINAL.value
    metrics = store.metrics()
    assert metrics["by_state"]["FAILED_TERMINAL"] == 1
    assert metrics["stats"]["retried"] == 2
    assert metrics["stats"]["dead_lettered"] == 1


@pytest.mark.parametrize("status_code", [400, 403, 404, 409, 422])
def test_terminal_4xx_policy_rejection_dead_letters_immediately(status_code):
    db = FakePgBlackboardDB()
    store = host.GoldbachOutboxStore(db)
    reconciler = host.OutboxReconciler(store)
    calls = 0

    def reject_4xx(_entry):
        nonlocal calls
        calls += 1
        raise HTTPError("https://www.goldbach.tech/api/claim", status_code, "policy rejected", {}, None)

    entry, outcome = reconciler.execute(
        action="claim",
        task_id=f"L-reject-{status_code}",
        attempt_scope="initial",
        dispatch=reject_4xx,
        max_attempts=5,
        now=100.0,
    )
    assert outcome == "terminal"
    assert entry["state"] == host.OutboxState.FAILED_TERMINAL.value
    assert entry["error_class"] == host.ErrorClass.TERMINAL.value
    assert entry["attempts"] == 1
    assert calls == 1

    # Next tick refuses to retry terminal 4xx policy rejections.
    entry2, outcome2 = reconciler.execute(
        action="claim",
        task_id=f"L-reject-{status_code}",
        attempt_scope="initial",
        dispatch=reject_4xx,
        max_attempts=5,
        now=999.0,
    )
    assert outcome2 == "terminal" and entry2["attempts"] == 1 and calls == 1


def test_gateway_report_accepts_legacy_and_hardened_outbox_metrics():
    legacy = host.gateway_report({"jobs": []})
    assert set(legacy) == {"jobs", "at"}

    hardened = host.gateway_report({
        "jobs": [],
        "outbox": {"version": 3, "total": 2, "active": 0, "by_state": {"RECONCILED": 2}},
        "sync_metrics": {"priority_sync_runs": 10, "grace_period_pauses": 1},
    })
    assert hardened["outbox"]["total"] == 2
    assert hardened["sync_metrics"]["grace_period_pauses"] == 1

    with pytest.raises(ValueError, match="invalid gateway report"):
        host.gateway_report({"jobs": [], "unexpected": {}})
    with pytest.raises(ValueError, match="invalid gateway outbox"):
        host.gateway_report({"jobs": [], "outbox": {"bad": ["list-not-allowed"]}})


# ---------------------------------------------------------------------------
# 5. Two-tier sync strategy (full routine vs lightweight priority/leased)
# ---------------------------------------------------------------------------


def test_two_tier_sync_priority_handles_grace_period_solved_reopen_and_rate_limit(tmp_path, monkeypatch):
    db = FakePgBlackboardDB()
    db.seed_task("L-leased-grace", leased_node=True, lease_expires_at=5000.0)
    db.seed_task("L-leased-solved", leased_node=True, lease_expires_at=5000.0)
    db.seed_task("L-low-idle", priority=10, leased_node=False, focused=False)

    svc = SimpleNamespace(db=db, verifier=SimpleNamespace(backend="mock"))
    # Prove full catalogue-status sweep is NEVER called during priority tier!
    monkeypatch.setattr(sync, "official", lambda *a, **kw: pytest.fail("full catalogue-status must not run in priority tier"))
    monkeypatch.setattr(sync.exploration, "stop_orders", lambda *a, **kw: None)
    monkeypatch.setattr(sync.exploration, "finish_lease", lambda *a, **kw: None)

    external = {
        "L-leased-grace": {
            "id": "L-leased-grace",
            "module": "Conjectures.Demo.OutboxGap",
            "statement": "True",
            "proved": False,
            "grace_period": True,
            "status": "grace_period",
        },
        "L-leased-solved": {
            "id": "L-leased-solved",
            "module": "Conjectures.Demo.OutboxGap",
            "statement": "True",
            "proved": True,
            "status": "proved",
        },
        "L-low-idle": {
            "id": "L-low-idle",
            "module": "Conjectures.Demo.OutboxGap",
            "statement": "True",
            "proved": True,
            "status": "proved",
        },
    }
    probed = []

    def fake_status(key):
        probed.append(key)
        return dict(external[key])

    monkeypatch.setattr(sync, "official_task_status", fake_status)

    report = sync.reconcile_priority(svc, {"owner": "operator"}, now=1000.0)
    assert report["tier"] == "priority"
    assert set(report["checked"]) == {"L-leased-grace", "L-leased-solved"}
    assert "L-low-idle" not in probed
    assert report["paused"] == ["L-leased-grace"]
    assert report["retired"] == ["L-leased-solved"]
    assert not report["deferred"] and not report["errors"]

    # L-leased-grace paused to STANDBY with grace note; L-leased-solved retired and node lease released!
    assert db.tasks["L-leased-grace"]["status"] == sync.STANDBY
    assert any(n["task_id"] == "L-leased-grace" and n["kind"] == "goldbach_grace_period" for n in db.task_notes)
    assert db.tasks["L-leased-solved"]["status"] == sync.PROVED
    assert db.nodes["root_L-leased-solved"]["status"] == "OPEN"
    assert db.tasks["L-low-idle"]["status"] == "ACTIVE"

    # External grace window lifts without verdict -> priority sync reopens task cleanly.
    external["L-leased-grace"].update(grace_period=False, status="open")
    report2 = sync.reconcile_priority(svc, {"owner": "operator"}, now=1020.0)
    assert report2["reopened"] == ["L-leased-grace"]
    assert db.tasks["L-leased-grace"]["status"] == "ACTIVE"

    # Rate-limit (HTTP 429) persists retry_after in PG and defers subsequent calls without probing.
    probed.clear()

    def rate_limited(_key):
        raise sync.RateLimited(1200.0)

    monkeypatch.setattr(sync, "official_task_status", rate_limited)
    report3 = sync.reconcile_priority(svc, {"owner": "operator"}, now=1050.0)
    assert report3["deferred"] is True
    assert host.GoldbachSyncStateStore(db).get_retry_after() == 1200.0

    monkeypatch.setattr(sync, "official_task_status", lambda _k: pytest.fail("must not probe during rate-limit window"))
    report4 = sync.reconcile_priority(svc, {"owner": "operator"}, now=1100.0)
    assert report4["deferred"] is True and report4["checked"] == []
    assert list(tmp_path.rglob("*.json")) == []


def test_run_two_tier_tick_schedules_full_and_priority_tiers(monkeypatch):
    db = FakePgBlackboardDB()
    svc = SimpleNamespace(db=db, verifier=SimpleNamespace(backend="mock"))
    calls = []

    def fake_full(service, config, *, include_diagnostics=False, now=None):
        calls.append(("full", now))
        host.GoldbachSyncStateStore(service.db).record_sync_run("full", now=now)
        return {"tier": "full", "focused": [], "retired": [], "errors": []}

    def fake_priority(service, config=None, *, max_tasks=32, now=None, **kw):
        calls.append(("priority", now))
        host.GoldbachSyncStateStore(service.db).record_sync_run("priority", checked=1, now=now)
        return {"tier": "priority", "checked": ["L-1"], "retired": [], "paused": [], "reopened": [], "deferred": False, "errors": []}

    monkeypatch.setattr(sync, "reconcile", fake_full)
    monkeypatch.setattr(sync, "reconcile_priority", fake_priority)

    # t=1000: full sync due first.
    r1 = sync.run_two_tier_tick(svc, {}, full_interval=300.0, priority_interval=15.0, now=1000.0)
    assert r1["tier"] == "full"
    # t=1020: full not due yet, priority due.
    r2 = sync.run_two_tier_tick(svc, {}, full_interval=300.0, priority_interval=15.0, now=1020.0)
    assert r2["tier"] == "priority"
    # t=1025: neither due -> idle.
    r3 = sync.run_two_tier_tick(svc, {}, full_interval=300.0, priority_interval=15.0, now=1025.0)
    assert r3["tier"] == "idle"
    # t=1310: full due again.
    r4 = sync.run_two_tier_tick(svc, {}, full_interval=300.0, priority_interval=15.0, now=1310.0)
    assert r4["tier"] == "full"
    assert calls == [("full", 1000.0), ("priority", 1020.0), ("full", 1310.0)]


def test_gateway_sync_priority_handles_grace_and_solved_without_full_sweep_or_sidecars(tmp_path, monkeypatch):
    db = FakePgBlackboardDB()
    db.seed_task("L-v286-grace", leased_node=True, lease_expires_at=9999.0)
    db.seed_task("L-v286-solved", leased_node=True, lease_expires_at=9999.0)
    db.seed_task("L-v286-idle", priority=10, leased_node=False)

    # Full catalogue sweep tools must NOT be called by sync_priority!
    monkeypatch.setattr(gw, "official", lambda *a, **kw: pytest.fail("catalogue-status must not be called"))
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda *a, **kw: pytest.fail("fetch_active_tasks must not be called"))

    gap_grace = {**GAP, "id": "L-v286-grace", "grace_period": True, "status": "grace_period"}
    gap_solved = {**GAP, "id": "L-v286-solved", "proved": True, "status": "proved"}
    gap_idle = {**GAP, "id": "L-v286-idle"}
    by_id = {"L-v286-grace": gap_grace, "L-v286-solved": gap_solved, "L-v286-idle": gap_idle}

    paused_updates = []

    def fake_request(_args, endpoint, payload=None):
        if endpoint == gw.API:
            return {"account": "Team", "mode": "before_submit", "candidates": []}
        if endpoint == gw.API + "/catalogue":
            return {
                ident: {"root": f"root_{ident}", "dispatch_enabled": True, "catalogue_paused": False, "priority": 10, "tags": []}
                for ident in by_id
            }
        if endpoint.startswith(gw.API + "/catalogue/"):
            ident = endpoint.rsplit("/", 1)[1]
            paused_updates.append((ident, payload))
            return {"ok": True}
        ident = endpoint.rsplit("/", 1)[1]
        return {**gw.contract(by_id[ident]), "root": f"root_{ident}", "catalogue_paused": False}

    probed = []

    def fake_public_json(problem, path):
        assert problem == "goldbach"
        ident = path.split("lemma=", 1)[1]
        probed.append(ident)
        return dict(by_id[ident])

    monkeypatch.setattr(gw, "request_json", fake_request)
    monkeypatch.setattr(gw, "public_json", fake_public_json)

    args = SimpleNamespace(state=tmp_path, repo=tmp_path, db=db, token="tok")
    report = gw.sync_priority(args, now=5000.0)
    assert report["tier"] == "priority"
    assert set(probed) == {"L-v286-grace", "L-v286-solved"}
    assert "L-v286-idle" not in probed
    assert report["grace_period"] == ["L-v286-grace"]
    assert report["solved"] == ["L-v286-solved"]
    assert set(report["paused"]) == {"L-v286-grace", "L-v286-solved"}
    assert len(paused_updates) == 2
    assert all(p == {"catalogue_paused": True} for _, p in paused_updates)
    assert host.GoldbachSyncStateStore(db).snapshot()["priority_sync_runs"] == 1
    assert list(tmp_path.rglob("*.json")) == []


# ---------------------------------------------------------------------------
# 6. Real PostgreSQL 16 integration tests (executed on CI with PROOFMESH_DATABASE_URL)
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not _HAS_PG, reason="requires PROOFMESH_DATABASE_URL (PostgreSQL 16)")
def test_pg16_outbox_cas_persistence_and_crash_recovery_across_reopen(tmp_path):
    from suite_helpers import mock_service

    db_path = tmp_path / "pg_outbox.db"
    remote_accepted = set()
    dispatch_calls = 0

    def flaky_dispatch(entry):
        nonlocal dispatch_calls
        dispatch_calls += 1
        remote_accepted.add(entry["submission_uuid"])
        raise TimeoutError("simulated timeout after remote accept")

    with mock_service(db_path) as svc:
        reconciler = host.OutboxReconciler(host.GoldbachOutboxStore(svc.db), base_backoff=10.0, jitter_ratio=0.0)
        entry1, status1 = reconciler.execute(
            action="submit",
            task_id="L-pg16-submit",
            artifact_sha256="pg16-sha",
            dispatch=flaky_dispatch,
            now=1000.0,
        )
        assert status1 == "deferred" and entry1["state"] == host.OutboxState.FAILED_RETRYABLE.value

    # Reopen against the same PG schema -> recover cleanly with zero local JSON sidecars.
    with mock_service(db_path) as svc:
        committed = []
        reconciler2 = host.OutboxReconciler(host.GoldbachOutboxStore(svc.db))
        entry2, status2 = reconciler2.execute(
            action="submit",
            task_id="L-pg16-submit",
            artifact_sha256="pg16-sha",
            dispatch=lambda _e: pytest.fail("must not double-submit on PG restart"),
            probe_remote=lambda e: host.RemoteProbeResult(
                accepted=(e["submission_uuid"] in remote_accepted),
                remote_ref="pg16-receipt",
            ),
            local_commit=lambda e: committed.append(e["remote_ref"]),
            now=1001.0,
        )
        assert status2 == "reconciled"
        assert entry2["submission_uuid"] == entry1["submission_uuid"]
        assert dispatch_calls == 1
        assert committed == ["pg16-receipt"]
    assert list(tmp_path.rglob("*.json")) == []


@pytest.mark.skipif(not _HAS_PG, reason="requires PROOFMESH_DATABASE_URL (PostgreSQL 16)")
def test_pg16_two_tier_priority_sync_grace_period_and_retirement_zero_sidecars(tmp_path, monkeypatch):
    from suite_helpers import mock_service

    with mock_service(tmp_path / "pg_two_tier.db") as svc:
        for tid in ("L-pg-grace", "L-pg-solved", "L-pg-idle"):
            svc.create_task(**public_gap({"id": tid, "module": GAP["module"], "statement": "True", "imports": ["Mathlib"]}))
        svc.claim_next_node("alice", task_ids=["L-pg-grace"], model_id="gpt-5.5")
        svc.claim_next_node("bob", task_ids=["L-pg-solved"], model_id="gpt-5.5")

        monkeypatch.setattr(sync, "official", lambda *a, **kw: pytest.fail("full sweep must not run"))
        statuses = {
            "L-pg-grace": {"id": "L-pg-grace", "module": GAP["module"], "statement": "True", "proved": False, "grace_period": True, "status": "grace_period"},
            "L-pg-solved": {"id": "L-pg-solved", "module": GAP["module"], "statement": "True", "proved": True, "status": "proved"},
        }
        monkeypatch.setattr(sync, "official_task_status", lambda k: dict(statuses[k]))

        report = sync.reconcile_priority(svc, {"owner": "operator"}, now=2000.0)
        assert set(report["checked"]) == {"L-pg-grace", "L-pg-solved"}
        assert report["paused"] == ["L-pg-grace"]
        assert report["retired"] == ["L-pg-solved"]
        assert svc.get_task_overview("L-pg-grace")["status"] == sync.STANDBY
        assert svc.get_task_overview("L-pg-solved")["status"] == sync.PROVED
        assert svc.get_task_overview("L-pg-idle")["status"] == "ACTIVE"
        assert not svc.claim_next_node("charlie", task_ids=["L-pg-grace"], model_id="gpt-5.5")["dispatched"]

        # Reopen after grace period lifts without verdict.
        statuses["L-pg-grace"].update(grace_period=False, status="open")
        reopen_report = sync.reconcile_priority(svc, {"owner": "operator"}, now=2020.0)
        assert reopen_report["reopened"] == ["L-pg-grace"]
        assert svc.get_task_overview("L-pg-grace")["status"] == "ACTIVE"

        # Verify read-only snapshot works with zero sidecars.
        with svc.db.transaction(write=False) as conn:
            priority_rows = host.list_priority_sync_tasks(conn, now=2025.0)
        assert [r["task_id"] for r in priority_rows] == ["L-pg-grace"]
    assert list(tmp_path.rglob("*.json")) == []


@pytest.mark.skipif(not _HAS_PG, reason="requires PROOFMESH_DATABASE_URL (PostgreSQL 16)")
def test_pg16_gateway_zero_sidecar_full_and_priority_sync(tmp_path, monkeypatch):
    from suite_helpers import mock_service
    from test_v02_ops import team_server

    official_repo = tmp_path / "official"
    official_repo.mkdir()
    _git(official_repo, "init", "-q", "-b", "main")
    _git(official_repo, "config", "user.name", "Test")
    _git(official_repo, "config", "user.email", "test@example.invalid")
    (official_repo / "research").mkdir()
    (official_repo / "research/gaps.json").write_text(json.dumps({"gaps": [GAP]}), encoding="utf-8")
    (official_repo / "research/problems.json").write_text("{}", encoding="utf-8")
    _git(official_repo, "add", "research")
    _git(official_repo, "commit", "-qm", "init")
    rev = _git(official_repo, "rev-parse", "HEAD")

    state_dir = tmp_path / "state"
    state_dir.mkdir()
    token = secrets.token_urlsafe()
    monkeypatch.setattr(gw, "UPSTREAM", official_repo.as_uri())
    monkeypatch.setattr(gw, "fetch_active_tasks", lambda _p: [{"id": GAP["id"], "points": 100, "readiness": "ready"}])
    monkeypatch.setattr(
        gw,
        "official",
        lambda _r, _a: json.dumps({
            "catalogue_revision": rev,
            "gaps": [{"id": GAP["id"], "proved": False, "generated": False, "claims_closed": False, "statement_sha256": "s1"}],
        }),
    )

    with mock_service(tmp_path / "pg_gw.db") as svc, team_server(svc, token=token) as base:
        args = SimpleNamespace(url=base, token=token, state=state_dir, repo=official_repo, db=svc.db)
        assert gw.sync(args) == 0
        assert not svc.get_task_overview(GAP["id"])["catalogue_paused"]

        # High-frequency priority sync detects grace period without full catalogue sweep.
        monkeypatch.setattr(gw, "official", lambda *a, **kw: pytest.fail("full sweep must not run"))
        monkeypatch.setattr(gw, "fetch_active_tasks", lambda *a, **kw: pytest.fail("fetch_active_tasks must not run"))
        monkeypatch.setattr(
            gw,
            "build_opener",
            lambda *_: SimpleNamespace(open=lambda _u, timeout=30: io.BytesIO(json.dumps({**GAP, "grace_period": True}).encode())),
        )
        priority_report = gw.sync_priority(args)
        assert priority_report["grace_period"] == [GAP["id"]]
        assert priority_report["paused"] == [GAP["id"]]
        assert svc.get_task_overview(GAP["id"])["catalogue_paused"] is True

    # Zero JSON sidecar files anywhere in gateway state directory!
    assert list(state_dir.rglob("*.json")) == []
