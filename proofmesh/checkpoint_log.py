"""Unified structured debug checkpoint logging (`pm.checkpoint.v1`) for ProofMesh Python components.

Pure Python standard library (zero third-party or Host-only imports) so it can be
bundled cleanly inside ``worker.pyz`` as well as used by Goldbach sync/gateway,
Host DB, and migration tooling.

Zero-overhead when ``PROOFMESH_CHECKPOINT_LOG`` is unset or falsy.
"""

from __future__ import annotations

import json
import os
import re
import sys
import threading
import time
from contextlib import contextmanager
from typing import Any

CHECKPOINT_SCHEMA = "pm.checkpoint.v1"
CHECKPOINT_ENABLED_ENV = "PROOFMESH_CHECKPOINT_LOG"
CHECKPOINT_PATH_ENV = "PROOFMESH_CHECKPOINT_LOG_PATH"
CHECKPOINT_SLOW_MS_ENV = "PROOFMESH_CHECKPOINT_SLOW_MS"
DEFAULT_CHECKPOINT_SLOW_MS = 250.0
MAX_CHECKPOINT_TEXT_BYTES = 512

_TRUTHY = frozenset({"1", "true", "yes", "on"})
_SENSITIVE_KEYS = frozenset({
    "token",
    "token_hash",
    "session_hash",
    "issuer_hash",
    "password",
    "secret",
    "kproof",
    "artifact",
    "proof_body",
    "merged_source",
    "authorization",
    "cookie",
})

_CTRL_BIDI_RE = re.compile(r"[\x00-\x1f\u202a-\u202e\u2066-\u2069]")
_BEARER_RE = re.compile(r"(?i)(\bbearer\s+)[^\s\"',;)}]+")
_PREFIX_TOKEN_RE = re.compile(r"(?:pm_web_|pmx_|ghp_|gho_|github_pat_)[^\s\"',;)}]+")
_PG_DSN_RE = re.compile(r"(postgres(?:ql)?://[^/\s:@\"']+:)(?:[^@\s\"']+)(@)")

_WRITE_LOCK = threading.Lock()


def is_checkpoint_enabled() -> bool:
    """Return True when ``PROOFMESH_CHECKPOINT_LOG`` is explicitly enabled."""
    raw = os.environ.get(CHECKPOINT_ENABLED_ENV, "")
    return raw.strip().lower() in _TRUTHY


def _slow_threshold_ms() -> float:
    raw = os.environ.get(CHECKPOINT_SLOW_MS_ENV, "").strip()
    if not raw:
        return DEFAULT_CHECKPOINT_SLOW_MS
    try:
        val = float(raw)
        if val > 0.0 and val == val and val != float("inf"):
            return val
    except ValueError:
        pass
    return DEFAULT_CHECKPOINT_SLOW_MS


def redact_text(value: Any) -> str:
    """Scrub credentials, PG DSN passwords, control chars, and bidi overrides."""
    text = str(value)
    text = _CTRL_BIDI_RE.sub(" ", text)
    text = _BEARER_RE.sub(r"\1<REDACTED>", text)
    text = _PREFIX_TOKEN_RE.sub("<REDACTED>", text)
    text = _PG_DSN_RE.sub(r"\1<REDACTED>\2", text)
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) > MAX_CHECKPOINT_TEXT_BYTES:
        clipped = encoded[: max(0, MAX_CHECKPOINT_TEXT_BYTES - 14)].decode("utf-8", errors="ignore")
        return clipped + "...[truncated]"
    return text


def _sanitize_value(val: Any) -> Any:
    if val is None or isinstance(val, (bool, int, float)):
        return val
    if isinstance(val, str):
        return redact_text(val)
    if isinstance(val, (list, tuple)):
        return [_sanitize_value(item) for item in val]
    if isinstance(val, dict):
        out: dict[str, Any] = {}
        for k, v in val.items():
            key = str(k)
            if key.lower() in _SENSITIVE_KEYS:
                out[key] = "<REDACTED>"
            else:
                out[key] = _sanitize_value(v)
        return out
    return redact_text(val)


def _non_empty(val: Any) -> str | None:
    if val is None:
        return None
    text = str(val).strip()
    return text if text else None


def _write_jsonl_line(line: str) -> None:
    data = (line + "\n").encode("utf-8", errors="replace")
    path = os.environ.get(CHECKPOINT_PATH_ENV, "").strip()
    with _WRITE_LOCK:
        if path:
            parent = os.path.dirname(path)
            if parent:
                os.makedirs(parent, exist_ok=True)
            flags = os.O_CREAT | os.O_WRONLY | os.O_APPEND
            fd = os.open(path, flags, 0o600)
            try:
                os.write(fd, data)
            finally:
                os.close(fd)
        else:
            sys.stderr.write(line + "\n")
            sys.stderr.flush()


def emit_checkpoint(
    *,
    service: str,
    layer: str,
    flow: str,
    stage: str,
    outcome: str = "ok",
    elapsed_ms: float = 0.0,
    request_id: str | None = None,
    task_id: str | None = None,
    node_id: str | None = None,
    lease_epoch: int | None = None,
    submission_id: str | None = None,
    job_id: str | None = None,
    worker_id: str | None = None,
    claim_id: str | None = None,
    outbox_key: str | None = None,
    member_id: str | None = None,
    before_state: str | None = None,
    after_state: str | None = None,
    pg_code: str | None = None,
    error_code: str | None = None,
    anomaly_flags: list[str] | tuple[str, ...] | None = None,
    detail: dict[str, Any] | None = None,
) -> dict[str, Any] | None:
    """Emit one ``pm.checkpoint.v1`` JSONL record if checkpoint logging is enabled.

    Never raises into caller business logic.
    """
    if not is_checkpoint_enabled():
        return None
    try:
        safe_elapsed = round(float(elapsed_ms), 2) if elapsed_ms and elapsed_ms >= 0.0 else 0.0
        flags: list[str] = []
        for flag in anomaly_flags or ():
            f = str(flag).strip()
            if f and f not in flags:
                flags.append(f)
        slow = safe_elapsed >= _slow_threshold_ms()
        if slow and "slow_stage" not in flags:
            flags.append("slow_stage")
        safe_detail = _sanitize_value(detail) if isinstance(detail, dict) else {}
        err_text = redact_text(error_code) if error_code is not None and str(error_code).strip() else None
        record: dict[str, Any] = {
            "schema": CHECKPOINT_SCHEMA,
            "ts_ms": int(time.time() * 1000),
            "service": str(service),
            "layer": str(layer),
            "flow": str(flow),
            "stage": str(stage),
            "outcome": str(outcome),
            "elapsed_ms": safe_elapsed,
            "slow": slow,
            "request_id": _non_empty(request_id),
            "task_id": _non_empty(task_id),
            "node_id": _non_empty(node_id),
            "lease_epoch": int(lease_epoch) if lease_epoch is not None else None,
            "submission_id": _non_empty(submission_id),
            "job_id": _non_empty(job_id),
            "worker_id": _non_empty(worker_id),
            "claim_id": _non_empty(claim_id),
            "outbox_key": _non_empty(outbox_key),
            "member_id": _non_empty(member_id),
            "before_state": _non_empty(before_state),
            "after_state": _non_empty(after_state),
            "pg_code": _non_empty(pg_code),
            "error_code": err_text,
            "anomaly_flags": flags,
            "detail": safe_detail,
        }
        line = json.dumps(record, ensure_ascii=False, separators=(",", ":"))
        _write_jsonl_line(line)
        return record
    except Exception:
        return None


@contextmanager
def checkpoint_span(
    *,
    service: str,
    layer: str,
    flow: str,
    stage: str,
    **kwargs: Any,
):
    """Context manager measuring elapsed_ms and emitting a checkpoint on exit."""
    if not is_checkpoint_enabled():
        yield {}
        return
    started = time.monotonic()
    ctx: dict[str, Any] = {
        "outcome": "ok",
        "anomaly_flags": list(kwargs.pop("anomaly_flags", ()) or ()),
        "detail": dict(kwargs.pop("detail", {}) or {}),
    }
    ctx.update(kwargs)
    try:
        yield ctx
    except BaseException as exc:
        if ctx.get("outcome") == "ok":
            ctx["outcome"] = "error"
        ctx.setdefault("error_code", type(exc).__name__)
        raise
    finally:
        elapsed_ms = (time.monotonic() - started) * 1000.0
        emit_checkpoint(
            service=service,
            layer=layer,
            flow=flow,
            stage=stage,
            elapsed_ms=elapsed_ms,
            **ctx,
        )
