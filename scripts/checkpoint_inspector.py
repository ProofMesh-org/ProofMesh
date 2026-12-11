#!/usr/bin/env python3
"""Standalone multi-source `pm.checkpoint.v1` JSONL trace waterfall & anomaly inspector.

Zero external dependencies (Python standard library only). Merges checkpoint
JSONL streams emitted by Rust `pm-host` and Python `pm-worker` /
`goldbach-sync` / `goldbach-gateway` / `pm-migrate`, reconstructs ordered
cross-service waterfalls, computes per-stage P50/P95/P99 latency & error rates,
and detects broken hops, state flaps, PG errors, and staging anomalies.
"""

from __future__ import annotations

import argparse
from collections import Counter, defaultdict
import json
import math
import pathlib
import re
import sys
from typing import Any

CHECKPOINT_SCHEMA = "pm.checkpoint.v1"
TRACE_KEYS = ("request_id", "job_id", "node_id", "task_id", "submission_id", "outbox_key")

_CTRL_BIDI_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\u202a-\u202e\u2066-\u2069]")
_BEARER_RE = re.compile(r"(?i)(\bbearer\s+)[^\s\"',;)}]+")
_PREFIX_TOKEN_RE = re.compile(r"(?:pm_web_|pmx_|ghp_|gho_|github_pat_)[^\s\"',;)}]+")
_PG_DSN_RE = re.compile(r"(postgres(?:ql)?://[^/\s:@\"']+:)(?:[^@\s\"']+)(@)")

# flag -> (role, check_id, severity, title)
ANOMALY_CATALOG: dict[str, tuple[str, str, str, str]] = {
    "enqueue_no_worker_bridge": (
        "prover",
        "CP-PRV-BRIDGE",
        "P0",
        "Rust public_verification_jobs enqueued without worker verification_jobs bridge",
    ),
    "stale_exec_class_on_done": (
        "prover",
        "CP-PRV-STALE-CLASS",
        "P1",
        "Worker DONE verdict left stale ENV_FAULT/TRANSPORT execution_class in public receipt",
    ),
    "submission_attempt_left_open": (
        "prover",
        "CP-PRV-OPEN-ATTEMPT",
        "P1",
        "commit_verified_proof wrote receipt without marking submission_attempts DONE",
    ),
    "init_deadline_uncapped": (
        "prover",
        "CP-PRV-INIT-DEADLINE",
        "P2",
        "Initial claim lease_expires_at exceeded initial_activity_deadline_at",
    ),
    "expired_takeover_budget_risk": (
        "prover",
        "CP-PRV-EXPIRED-TAKEOVER",
        "P2",
        "Expired lease taken over directly without resetting prior verify_attempts_used",
    ),
    "lease_shrunk_on_renew": (
        "prover",
        "CP-PRV-LEASE-SHRUNK",
        "P1",
        "renew_lease produced an expiry earlier than previous lease_expires_at",
    ),
    "blank_checkpoint_marked_saved": (
        "prover",
        "CP-PRV-BLANK-CP",
        "P2",
        "Blank checkpoint_code recorded as saved",
    ),
    "failed_false_missing": (
        "prover",
        "CP-PRV-FALSE-STATE",
        "P1",
        "STATEMENT_FALSE report did not transition node to FAILED_FALSE",
    ),
    "silent_drop_exploration_fields": (
        "planner",
        "CP-PLN-SILENT-DROP",
        "P1",
        "update_task_policy dropped exploration_* fields with no Python fallback configured",
    ),
    "untrusted_claimed_authoritative": (
        "verifier",
        "CP-VRF-UNTRUSTED-AUTH",
        "P0",
        "Untrusted verifier worker claimed an AUTHORITATIVE verification job",
    ),
    "cert_ready_null_artifact": (
        "verifier",
        "CP-VRF-CERT-NULL-ART",
        "P0",
        "Certificate job marked READY with NULL artifact",
    ),
    "empty_cert_admission": (
        "verifier",
        "CP-VRF-EMPTY-CERT-ADM",
        "P1",
        "Certificate job claimed with empty worker_admission",
    ),
    "slot_thread_fatal_exception": (
        "verifier",
        "CP-VRF-SLOT-CRASH",
        "P0",
        "Verifier worker slot thread exited on uncaught exception",
    ),
    "wire_missing_required_key": (
        "verifier",
        "CP-VRF-WIRE-DRIFT",
        "P0",
        "Host/Worker wire payload missing required key (source/lease_ttl)",
    ),
    "module_builds_empty_container": (
        "verifier",
        "CP-VRF-EMPTY-BUILDS",
        "P1",
        "Lean verifier heartbeat reported empty module_builds inventory",
    ),
    "cgroup_oom_detected": (
        "verifier",
        "CP-VRF-CGROUP-OOM",
        "P1",
        "Lean compile triggered cgroup OOM kill or out-of-memory error",
    ),
    "lease_lost_mid_compile": (
        "verifier",
        "CP-VRF-LEASE-LOST",
        "P2",
        "Verifier worker lost job lease mid-compile",
    ),
    "complete_409_conflict": (
        "verifier",
        "CP-VRF-COMPLETE-409",
        "P2",
        "Verifier worker completion hit HTTP 409 lease conflict",
    ),
    "double_retire_poison": (
        "goldbach",
        "CP-GLD-RETIRE-POISON",
        "P0",
        "Goldbach task retired twice, poisoning goldbach_retired_from with GOLDBACH_PROVED",
    ),
    "reopen_poisoned_proved": (
        "goldbach",
        "CP-GLD-REOPEN-POISON",
        "P0",
        "Goldbach reopen_task restored poisoned GOLDBACH_PROVED state",
    ),
    "dispatching_reclaimed_concurrently": (
        "goldbach",
        "CP-GLD-CONCURRENT-OUTBOX",
        "P0",
        "OutboxReconciler concurrently reclaimed an in-flight DISPATCHING entry",
    ),
    "terminal_on_first_attempt": (
        "goldbach",
        "CP-GLD-TERM-FIRST",
        "P1",
        "Goldbach outbox moved to FAILED_TERMINAL on first attempt",
    ),
    "illegal_state_transition": (
        "goldbach",
        "CP-GLD-ILLEGAL-TRANS",
        "P1",
        "Goldbach outbox attempted illegal state transition",
    ),
    "gateway_host_404": (
        "goldbach",
        "CP-GLD-HOST-404",
        "P0",
        "Goldbach gateway request to Host returned HTTP 404",
    ),
    "priority_limit_32_saturated": (
        "goldbach",
        "CP-GLD-PRIO-SATURATED",
        "P2",
        "Goldbach priority sync queue hit max_tasks cap (starvation risk)",
    ),
    "pg_deadlock_40P01": (
        "sre-pg",
        "CP-SRE-DEADLOCK",
        "P0",
        "PostgreSQL deadlock detected (SQLSTATE 40P01)",
    ),
    "pg_unique_23505_summary": (
        "sre-pg",
        "CP-SRE-SUMMARY-23505",
        "P1",
        "PostgreSQL unique constraint violation on node_summary_changes (23505)",
    ),
    "pg_pool_timeout": (
        "sre-pg",
        "CP-SRE-POOL-TIMEOUT",
        "P1",
        "PostgreSQL connection pool acquisition timed out",
    ),
    "pg_statement_timeout_57014": (
        "sre-pg",
        "CP-SRE-STMT-TIMEOUT",
        "P1",
        "PostgreSQL statement timeout (SQLSTATE 57014)",
    ),
    "pg_invalid_json_22P02": (
        "sre-pg",
        "CP-SRE-INVALID-JSON",
        "P1",
        "PostgreSQL invalid JSONB cast (SQLSTATE 22P02)",
    ),
    "statement_timeout_disabled": (
        "sre-pg",
        "CP-SRE-TIMEOUT-OFF",
        "P2",
        "PostgreSQL pool configured with statement_timeout=0",
    ),
    "reclaim_storm": (
        "sre-pg",
        "CP-SRE-RECLAIM-STORM",
        "P1",
        "Background reclaimer burst exceeded storm threshold",
    ),
    "vjob_expired_null_result": (
        "sre-pg",
        "CP-SRE-VJOB-NULL-RES",
        "P1",
        "Rust reclaimer expired verification_jobs leaving NULL result_json",
    ),
    "epoch_vs_attempts_mismatch": (
        "sre-pg",
        "CP-SRE-EPOCH-MISMATCH",
        "P1",
        "Python DB reclaimer matched verification_attempts.epoch using attempts column",
    ),
    "lock_order_sessions_first": (
        "sre-pg",
        "CP-SRE-LOCK-ORDER",
        "P1",
        "release_prover_agent_tx updated contribution_sessions before nodes",
    ),
    "commit_before_verify": (
        "sre-pg",
        "CP-SRE-MIGRATE-ORDER",
        "P2",
        "SQLite->PG migration committed before post-migration checksum verification",
    ),
    "post_commit_verify_failed": (
        "sre-pg",
        "CP-SRE-MIGRATE-VERIFY-FAIL",
        "P0",
        "SQLite->PG post-commit verification failed",
    ),
    "fallback_without_upstream": (
        "sre-pg",
        "CP-SRE-FALLBACK-NONE",
        "P1",
        "Fallback route triggered with no PROOFMESH_FALLBACK_UPSTREAM configured",
    ),
    "revoke_without_lease_release": (
        "security",
        "CP-SEC-REVOKE-LEASE",
        "P0",
        "Credential or session revocation did not release active node leases",
    ),
    "instance_non_prover_issuer": (
        "security",
        "CP-SEC-INST-ISSUER",
        "P0",
        "Non-prover dynamic member_token accepted as Prover instance issuer",
    ),
    "http_5xx": (
        "sre-pg",
        "CP-SRE-HTTP-5XX",
        "P1",
        "pm-host HTTP layer returned 5xx server error",
    ),
    "request_timeout": (
        "sre-pg",
        "CP-SRE-REQ-TIMEOUT",
        "P1",
        "pm-host native request timed out (504)",
    ),
    "upstream_timeout": (
        "sre-pg",
        "CP-SRE-UPSTREAM-TIMEOUT",
        "P1",
        "pm-host Python fallback upstream timed out (502)",
    ),
}


def redact_evidence(text: str, *, max_chars: int = 2000) -> str:
    """Scrub credentials, PG DSN passwords, and bidi overrides from output evidence."""
    out = _CTRL_BIDI_RE.sub(" ", str(text))
    out = _BEARER_RE.sub(r"\1<REDACTED>", out)
    out = _PREFIX_TOKEN_RE.sub("<REDACTED>", out)
    out = _PG_DSN_RE.sub(r"\1<REDACTED>\2", out)
    if len(out) > max_chars:
        out = out[: max_chars - 16] + "...[truncated]"
    return out


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return round(ordered[0], 2)
    rank = (p / 100.0) * (len(ordered) - 1)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return round(ordered[lo], 2)
    frac = rank - lo
    return round(ordered[lo] + (ordered[hi] - ordered[lo]) * frac, 2)


def load_checkpoints(paths: list[str | pathlib.Path]) -> tuple[list[dict[str, Any]], dict[str, int]]:
    """Load and chronologically merge `pm.checkpoint.v1` JSONL events across files."""
    events: list[dict[str, Any]] = []
    meta = {"files_read": 0, "lines_total": 0, "events_valid": 0, "lines_ignored": 0}
    seq = 0
    for raw_path in paths:
        path = pathlib.Path(raw_path).expanduser()
        if not path.is_file():
            continue
        meta["files_read"] += 1
        with path.open("r", encoding="utf-8", errors="replace") as handle:
            for line in handle:
                text = line.strip()
                if not text:
                    continue
                meta["lines_total"] += 1
                try:
                    obj = json.loads(text)
                except ValueError:
                    meta["lines_ignored"] += 1
                    continue
                if not isinstance(obj, dict) or obj.get("schema") != CHECKPOINT_SCHEMA:
                    meta["lines_ignored"] += 1
                    continue
                obj.setdefault("anomaly_flags", [])
                obj.setdefault("detail", {})
                obj["_seq"] = seq
                seq += 1
                events.append(obj)
                meta["events_valid"] += 1
    events.sort(key=lambda e: (int(e.get("ts_ms") or 0), int(e.get("_seq") or 0)))
    return events, meta


def compute_stage_stats(events: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    by_stage: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for ev in events:
        by_stage[str(ev.get("stage") or "unknown")].append(ev)

    stats: dict[str, dict[str, Any]] = {}
    for stage, items in sorted(by_stage.items()):
        latencies = [float(e.get("elapsed_ms") or 0.0) for e in items]
        errors = sum(1 for e in items if e.get("outcome") not in ("ok", "fallback"))
        slow_cnt = sum(1 for e in items if e.get("slow") is True)
        flags = Counter(
            str(flag)
            for e in items
            for flag in (e.get("anomaly_flags") or [])
            if str(flag)
        )
        services = sorted({str(e.get("service") or "unknown") for e in items})
        stats[stage] = {
            "count": len(items),
            "errors": errors,
            "error_rate": round(errors / len(items), 4) if items else 0.0,
            "slow_count": slow_cnt,
            "avg_ms": round(sum(latencies) / len(latencies), 2) if latencies else 0.0,
            "p50_ms": percentile(latencies, 50),
            "p95_ms": percentile(latencies, 95),
            "p99_ms": percentile(latencies, 99),
            "max_ms": round(max(latencies), 2) if latencies else 0.0,
            "services": services,
            "anomaly_flags": dict(flags.most_common()),
        }
    return stats


def build_waterfalls(
    events: list[dict[str, Any]],
    *,
    trace_by: str = "request_id",
    trace_id: str | None = None,
    only_anomalies: bool = False,
) -> list[dict[str, Any]]:
    if trace_by not in TRACE_KEYS:
        raise ValueError(f"unsupported trace_by {trace_by!r}; expected one of {TRACE_KEYS}")
    groups: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for ev in events:
        key = ev.get(trace_by)
        if not key:
            continue
        key_str = str(key)
        if trace_id is not None and key_str != trace_id:
            continue
        groups[key_str].append(ev)

    waterfalls: list[dict[str, Any]] = []
    for key_str, items in groups.items():
        items.sort(key=lambda e: (int(e.get("ts_ms") or 0), int(e.get("_seq") or 0)))
        start_ts = int(items[0].get("ts_ms") or 0)
        end_ts = int(items[-1].get("ts_ms") or start_ts)
        all_flags = sorted({
            str(flag)
            for e in items
            for flag in (e.get("anomaly_flags") or [])
            if str(flag)
        })
        has_error = any(e.get("outcome") not in ("ok", "fallback") for e in items)
        if only_anomalies and not all_flags and not has_error:
            continue
        hops = [
            {
                "ts_ms": int(e.get("ts_ms") or 0),
                "offset_ms": int(e.get("ts_ms") or 0) - start_ts,
                "service": e.get("service"),
                "layer": e.get("layer"),
                "flow": e.get("flow"),
                "stage": e.get("stage"),
                "outcome": e.get("outcome"),
                "elapsed_ms": e.get("elapsed_ms", 0.0),
                "before_state": e.get("before_state"),
                "after_state": e.get("after_state"),
                "pg_code": e.get("pg_code"),
                "error_code": e.get("error_code"),
                "anomaly_flags": list(e.get("anomaly_flags") or []),
            }
            for e in items
        ]
        waterfalls.append({
            "trace_by": trace_by,
            "trace_id": key_str,
            "start_ts_ms": start_ts,
            "end_ts_ms": end_ts,
            "span_ms": max(0, end_ts - start_ts),
            "hop_count": len(hops),
            "has_error": has_error,
            "anomaly_flags": all_flags,
            "hops": hops,
        })
    waterfalls.sort(key=lambda w: (w["start_ts_ms"], w["trace_id"]))
    return waterfalls


def detect_broken_hops(events: list[dict[str, Any]]) -> list[dict[str, Any]]:
    broken: list[dict[str, Any]] = []
    claimed_jobs = {str(e["job_id"]) for e in events if e.get("stage") == "vjob.claim.host" and e.get("job_id")}
    claimed_nodes = {
        (str(e["node_id"]), e.get("lease_epoch"))
        for e in events
        if e.get("stage") == "vjob.claim.host" and e.get("node_id")
    }
    worker_seen_jobs = {
        str(e["job_id"])
        for e in events
        if e.get("stage") in ("worker.slot.claim", "worker.slot.complete", "vjob.complete.host")
        and e.get("job_id")
    }
    host_completed_jobs = {
        str(e["job_id"])
        for e in events
        if e.get("stage") == "vjob.complete.host" and e.get("job_id")
    }

    for ev in events:
        if ev.get("stage") == "mcp.enqueue.done" and ev.get("after_state") == "QUEUED":
            if (ev.get("detail") or {}).get("replayed"):
                continue
            jid = str(ev.get("job_id") or "")
            nkey = (str(ev.get("node_id") or ""), ev.get("lease_epoch"))
            if jid and jid not in claimed_jobs and nkey not in claimed_nodes:
                broken.append({
                    "kind": "enqueue_without_worker_claim",
                    "role": "prover",
                    "severity": "P0",
                    "entity_id": jid,
                    "node_id": ev.get("node_id"),
                    "from_stage": "mcp.enqueue.done",
                    "missing_stage": "vjob.claim.host",
                    "ts_ms": ev.get("ts_ms"),
                })

    for ev in events:
        if ev.get("stage") == "vjob.claim.host" and (ev.get("detail") or {}).get("queue") == "verification":
            jid = str(ev.get("job_id") or "")
            if jid and jid not in worker_seen_jobs:
                broken.append({
                    "kind": "claim_without_worker_execution",
                    "role": "verifier",
                    "severity": "P1",
                    "entity_id": jid,
                    "worker_id": ev.get("worker_id"),
                    "from_stage": "vjob.claim.host",
                    "missing_stage": "worker.slot.complete|vjob.complete.host",
                    "ts_ms": ev.get("ts_ms"),
                })

    for ev in events:
        if (
            ev.get("stage") == "worker.slot.complete"
            and ev.get("outcome") == "ok"
            and (ev.get("detail") or {}).get("queue") == "verification"
        ):
            jid = str(ev.get("job_id") or "")
            if jid and jid not in host_completed_jobs:
                broken.append({
                    "kind": "worker_complete_without_host_ack",
                    "role": "verifier",
                    "severity": "P1",
                    "entity_id": jid,
                    "worker_id": ev.get("worker_id"),
                    "from_stage": "worker.slot.complete",
                    "missing_stage": "vjob.complete.host",
                    "ts_ms": ev.get("ts_ms"),
                })

    outbox_last: dict[str, dict[str, Any]] = {}
    for ev in events:
        if ev.get("stage") in ("gb.outbox.transition", "gb.outbox.dispatch") and ev.get("outbox_key"):
            outbox_last[str(ev["outbox_key"])] = ev
    for okey, last_ev in outbox_last.items():
        if last_ev.get("after_state") in ("DISPATCHING", "REMOTE_ACCEPTED"):
            broken.append({
                "kind": "outbox_unsettled_inflight",
                "role": "goldbach",
                "severity": "P1",
                "entity_id": okey,
                "task_id": last_ev.get("task_id"),
                "from_stage": last_ev.get("stage"),
                "missing_stage": "gb.outbox.transition(RECONCILED|FAILED_TERMINAL)",
                "ts_ms": last_ev.get("ts_ms"),
            })

    return broken


def detect_state_flaps(events: list[dict[str, Any]], *, min_flips: int = 2) -> list[dict[str, Any]]:
    histories: dict[tuple[str, str], list[tuple[str | None, str]]] = defaultdict(list)
    for ev in events:
        stage = str(ev.get("stage") or "")
        before = ev.get("before_state")
        after = ev.get("after_state")
        if not after:
            continue
        if stage == "gb.task.transition" and ev.get("task_id"):
            histories[("goldbach_task", str(ev["task_id"]))].append((before, str(after)))
        elif stage.startswith("mcp.") and ev.get("node_id") and before and before != after:
            histories[("node", str(ev["node_id"]))].append((str(before), str(after)))

    flaps: list[dict[str, Any]] = []
    for (kind, entity_id), seq in sorted(histories.items()):
        seen_states: list[str] = []
        revisits = 0
        for before, after in seq:
            if not seen_states and before:
                seen_states.append(before)
            if after in seen_states:
                revisits += 1
            seen_states.append(after)
        if revisits >= min_flips:
            flaps.append({
                "entity_kind": kind,
                "entity_id": entity_id,
                "role": "goldbach" if kind == "goldbach_task" else "prover",
                "revisits": revisits,
                "sequence": seen_states[:12],
            })
    return flaps


def inspect_checkpoint_files(
    paths: list[str | pathlib.Path],
    *,
    trace_by: str = "request_id",
    trace_id: str | None = None,
    only_anomalies: bool = False,
) -> dict[str, Any]:
    events, meta = load_checkpoints(paths)
    stage_stats = compute_stage_stats(events)
    broken_hops = detect_broken_hops(events)
    state_flaps = detect_state_flaps(events)
    waterfalls = build_waterfalls(
        events,
        trace_by=trace_by,
        trace_id=trace_id,
        only_anomalies=only_anomalies,
    )
    pg_codes = Counter(str(e["pg_code"]) for e in events if e.get("pg_code"))
    anomaly_counts = Counter(
        str(flag)
        for e in events
        for flag in (e.get("anomaly_flags") or [])
        if str(flag)
    )
    findings: list[dict[str, Any]] = []
    for flag, count in anomaly_counts.most_common():
        if flag == "slow_stage":
            continue
        role, check_id, severity, title = ANOMALY_CATALOG.get(
            flag,
            ("sre-pg", f"CP-ANOM-{flag.upper()[:24]}", "P2", f"Checkpoint anomaly flag: {flag}"),
        )
        findings.append({
            "role": role,
            "check_id": check_id,
            "severity": severity,
            "flag": flag,
            "count": count,
            "title": title,
        })

    has_critical = (
        any(f["severity"] in ("P0", "P1") for f in findings)
        or any(b["severity"] in ("P0", "P1") for b in broken_hops)
        or bool(state_flaps)
    )
    return {
        "schema": CHECKPOINT_SCHEMA,
        "meta": meta,
        "pg_codes": dict(pg_codes.most_common()),
        "anomaly_counts": dict(anomaly_counts.most_common()),
        "stage_stats": stage_stats,
        "broken_hops": broken_hops,
        "state_flaps": state_flaps,
        "findings": findings,
        "waterfalls": waterfalls,
        "has_critical": has_critical,
    }


def format_report_text(report: dict[str, Any], *, max_waterfalls: int = 10) -> str:
    lines: list[str] = []
    meta = report["meta"]
    lines.append(
        f"=== ProofMesh Checkpoint Inspector ({meta['events_valid']} events from {meta['files_read']} file(s), "
        f"ignored={meta['lines_ignored']}) ==="
    )
    if report["stage_stats"]:
        lines.append("\n[Stage Latency & Error Summary]")
        lines.append(f"{'STAGE':30s} {'CNT':>5s} {'ERR':>4s} {'SLOW':>4s} {'P50':>7s} {'P95':>7s} {'P99':>7s} {'MAX':>7s}")
        for stage, st in report["stage_stats"].items():
            lines.append(
                f"{stage:30s} {st['count']:5d} {st['errors']:4d} {st['slow_count']:4d} "
                f"{st['p50_ms']:7.2f} {st['p95_ms']:7.2f} {st['p99_ms']:7.2f} {st['max_ms']:7.2f}"
            )
    if report["findings"]:
        lines.append("\n[Findings]")
        for item in report["findings"]:
            lines.append(f"  - [{item['severity']}][{item['role']}] {item['check_id']} ({item['flag']} x{item['count']}): {item['title']}")
    if report["pg_codes"]:
        lines.append("\n[PostgreSQL SQLSTATEs]")
        for code, count in report["pg_codes"].items():
            lines.append(f"  - {code}: {count}")
    if report["broken_hops"]:
        lines.append(f"\n[Broken Hops ({len(report['broken_hops'])})]")
        for item in report["broken_hops"][:20]:
            lines.append(
                f"  - [{item['severity']}] {item['kind']} entity={item['entity_id']} "
                f"after={item['from_stage']} missing={item['missing_stage']}"
            )
    if report["state_flaps"]:
        lines.append(f"\n[State Flaps ({len(report['state_flaps'])})]")
        for flap in report["state_flaps"][:20]:
            lines.append(
                f"  - {flap['entity_kind']}={flap['entity_id']} revisits={flap['revisits']} "
                f"seq={' -> '.join(flap['sequence'])}"
            )
    if report["waterfalls"]:
        lines.append(f"\n[Waterfalls (showing up to {max_waterfalls} of {len(report['waterfalls'])})]")
        for wf in report["waterfalls"][:max_waterfalls]:
            flags_str = ",".join(wf["anomaly_flags"]) or "-"
            lines.append(
                f"  Trace {wf['trace_by']}={wf['trace_id']} hops={wf['hop_count']} "
                f"span={wf['span_ms']}ms flags=[{flags_str}]"
            )
            for hop in wf["hops"]:
                trans = f" {hop['before_state']}->{hop['after_state']}" if hop["after_state"] else ""
                hflags = f" flags={hop['anomaly_flags']}" if hop["anomaly_flags"] else ""
                lines.append(
                    f"    +{hop['offset_ms']:5d}ms [{hop['service']}/{hop['layer']}] "
                    f"{hop['stage']} ({hop['outcome']}, {hop['elapsed_ms']}ms){trans}{hflags}"
                )
    return redact_evidence("\n".join(lines), max_chars=200_000)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        prog="checkpoint-inspector",
        description="Analyze ProofMesh pm.checkpoint.v1 JSONL traces across Rust and Python services.",
    )
    p.add_argument("--file", action="append", required=True, dest="files", help="Checkpoint JSONL file path (repeatable).")
    p.add_argument("--trace-by", choices=TRACE_KEYS, default="request_id", help="Correlation key for waterfall grouping.")
    p.add_argument("--trace-id", default=None, help="Filter waterfalls to a single correlation ID.")
    p.add_argument("--only-anomalies", action="store_true", help="Only display waterfalls with errors or anomaly_flags.")
    p.add_argument("--max-waterfalls", type=int, default=10, help="Maximum waterfalls to print (default: 10).")
    p.add_argument("--json-out", default=None, help="Optional path to write full JSON inspection report.")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    report = inspect_checkpoint_files(
        args.files,
        trace_by=args.trace_by,
        trace_id=args.trace_id,
        only_anomalies=args.only_anomalies,
    )
    if args.json_out:
        pathlib.Path(args.json_out).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    print(format_report_text(report, max_waterfalls=args.max_waterfalls))
    return 2 if report["has_critical"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
