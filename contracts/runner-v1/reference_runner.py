#!/usr/bin/env python3
"""Minimal pure-stdlib reference CLI for ProofMesh Lab Runner Contract v1.

Implements:
- Strict contract validation for ``job.schema.json`` and ``result.schema.json``
  with zero external dependencies (Python 3.11+ stdlib only).
- Canonical SHA-256 digests (``config_sha256`` and deterministic ``result_sha256``).
- Two built-in runner modes:
  * ``lab_probe``: deterministic bounded numerical/parity range probe (plus
    ``delay_probe`` for cross-platform timeout testing). Execution-level
    ``verdict="passed"`` indicates probe completion only and NEVER sets PM
    ``verification_status="verified"`` or auto-accepts deliveries.
  * ``lean4``: offline contract dry-run and static input validation. ALWAYS
    emits ``verdict="not_run"``, ``ok=false``, ``trusted_execution=false`` and
    NEVER forges ``passed`` without a real trusted Lean 4 compiler.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from typing import Any

SCHEMA_VERSION = 1
U64_MAX = 18_446_744_073_709_551_615
MAX_JOB_FILE_BYTES = 1_048_576
MAX_JSON_DEPTH = 128
MAX_DIAGNOSTICS_LEN = 16_384
MAX_ARTIFACTS = 128
MAX_ARTIFACT_BYTES = 1_073_741_824
MAX_PROBE_BOUND = 1_000_000

EXIT_OK = 0
EXIT_FAILED = 1
EXIT_INVALID_INPUT = 2
EXIT_INFRA_FAULT = 3
EXIT_TIMEOUT = 124

IDENTIFIER_RE = re.compile(r"\A[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}\Z")
RUNNER_KIND_RE = re.compile(r"\A[a-z0-9][a-z0-9_-]{1,63}\Z")
SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
ARTIFACT_NAME_RE = re.compile(
    r"\A[A-Za-z0-9](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-])*"
    r"(?:/[A-Za-z0-9](?:[A-Za-z0-9_-]|\.[A-Za-z0-9_-])*)*\Z"
)
MEDIA_TYPE_RE = re.compile(
    r"\A[a-z0-9][a-z0-9!#$&^_.+-]{0,62}/[a-z0-9][a-z0-9!#$&^_.+-]{0,62}\Z"
)
LEAN_IMPORT_RE = re.compile(r"\A[A-Za-z][A-Za-z0-9_.]*\Z")

VERDICTS = frozenset({"passed", "failed", "not_run", "infra_fault"})
FAILURE_CLASSES = frozenset(
    {None, "proof_rejected", "resource_limit", "timeout", "environment", "invalid_input"}
)
INFRA_FAILURE_CLASSES = frozenset(
    {"resource_limit", "timeout", "environment", "invalid_input"}
)
NETWORK_POLICIES = frozenset({"none", "restricted"})

JOB_REQUIRED_KEYS = frozenset(
    {"schema_version", "job_id", "runner_kind", "params", "timeout_secs", "resource_limits"}
)
JOB_PROVENANCE_STR_KEYS = (
    "project_id",
    "work_id",
    "bench_id",
    "manifest_version",
    "request_id",
    "capability",
    "environment_id",
    "source_delivery_id",
)
JOB_PROVENANCE_INT_KEYS = ("work_version", "source_version")
JOB_ALLOWED_KEYS = (
    JOB_REQUIRED_KEYS
    | frozenset(JOB_PROVENANCE_STR_KEYS)
    | frozenset(JOB_PROVENANCE_INT_KEYS)
    | frozenset({"input_content_sha256"})
)

RESULT_REQUIRED_KEYS = frozenset(
    {
        "schema_version",
        "job_id",
        "runner_kind",
        "ok",
        "verdict",
        "failure_class",
        "trusted_execution",
        "config_sha256",
        "result_sha256",
        "metrics",
        "artifacts",
        "diagnostics",
    }
)
RESULT_ALLOWED_KEYS = (
    RESULT_REQUIRED_KEYS
    | frozenset(JOB_PROVENANCE_STR_KEYS)
    | frozenset(JOB_PROVENANCE_INT_KEYS)
    | frozenset({"summary"})
)
RESOURCE_LIMIT_REQUIRED_KEYS = frozenset(
    {"max_memory_mb", "max_cpus", "max_output_bytes"}
)
RESOURCE_LIMIT_ALLOWED_KEYS = RESOURCE_LIMIT_REQUIRED_KEYS | frozenset({"network"})
ARTIFACT_REQUIRED_KEYS = frozenset({"name", "sha256", "bytes", "media_type"})


class _InvalidParamsError(Exception):
    """Raised when runner-specific params violate input constraints."""


class _TimeoutExceeded(Exception):
    """Raised when wall-clock execution exceeds job.timeout_secs."""


class _ResourceLimitExceeded(Exception):
    """Raised when execution exceeds job.resource_limits."""


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_number(value: Any) -> bool:
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def _is_bool(value: Any) -> bool:
    return isinstance(value, bool)


def _is_str(value: Any) -> bool:
    return isinstance(value, str)


def _reject_json_constant(token: str) -> Any:
    raise ValueError(f"non-standard JSON numeric constant not allowed: {token}")


def _reject_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj: dict[str, Any] = {}
    for key, val in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON object key: {key!r}")
        obj[key] = val
    return obj


def _check_utf8_encodable(text: str) -> None:
    try:
        text.encode("utf-8")
    except UnicodeEncodeError as exc:
        raise ValueError(f"lone UTF-16 surrogate not allowed in JSON string: {exc}") from exc


def _validate_json_tree(root: Any, *, max_depth: int = MAX_JSON_DEPTH) -> None:
    """Iteratively reject lone UTF-16 surrogates and excessive JSON nesting depth."""
    stack: list[tuple[Any, int]] = [(root, 0)]
    while stack:
        item, depth = stack.pop()
        if depth > max_depth:
            raise ValueError(f"JSON nesting depth exceeds maximum {max_depth}")
        if isinstance(item, str):
            _check_utf8_encodable(item)
        elif isinstance(item, dict):
            next_depth = depth + 1
            if next_depth > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum {max_depth}")
            for k, v in item.items():
                if isinstance(k, str):
                    _check_utf8_encodable(k)
                stack.append((v, next_depth))
        elif isinstance(item, list):
            next_depth = depth + 1
            if next_depth > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum {max_depth}")
            for elem in item:
                stack.append((elem, next_depth))


def loads_strict_json(text: str) -> Any:
    """Parse JSON while rejecting NaN/Infinity, duplicate keys, lone surrogates, and deep nesting."""
    doc = json.loads(
        text,
        parse_constant=_reject_json_constant,
        object_pairs_hook=_reject_duplicate_keys,
    )
    _validate_json_tree(doc)
    return doc


def _read_bounded_bytes(path: Path, max_bytes: int) -> tuple[bytes, bool]:
    """Read at most max_bytes + 1 bytes to prevent unbounded memory allocation."""
    with path.open("rb") as handle:
        data = handle.read(max_bytes + 1)
    return data, len(data) > max_bytes


def canonical_json_bytes(obj: Any) -> bytes:
    """Encode an object to canonical compact UTF-8 JSON bytes."""
    return json.dumps(
        obj,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=False,
        allow_nan=False,
    ).encode("utf-8")


def sha256_bytes(data: bytes) -> str:
    """Compute lowercase hexadecimal SHA-256 digest of bytes."""
    return hashlib.sha256(data).hexdigest()


def compute_config_sha256(job: dict[str, Any]) -> str:
    """Compute canonical config_sha256 over {schema_version, runner_kind, params}."""
    payload = {
        "schema_version": job["schema_version"],
        "runner_kind": job["runner_kind"],
        "params": job["params"],
    }
    return sha256_bytes(canonical_json_bytes(payload))


def compute_result_sha256(result: dict[str, Any]) -> str:
    """Compute deterministic result_sha256 excluding result_sha256 and metrics.duration_ms."""
    core: dict[str, Any] = {}
    for key, value in result.items():
        if key == "result_sha256":
            continue
        if key == "metrics" and isinstance(value, dict):
            core[key] = {k: v for k, v in value.items() if k != "duration_ms"}
        elif key == "artifacts" and isinstance(value, list):
            core[key] = sorted(
                value,
                key=lambda item: item.get("name", "") if isinstance(item, dict) else "",
            )
        else:
            core[key] = value
    return sha256_bytes(canonical_json_bytes(core))


def _validate_provenance(doc: dict[str, Any], errors: list[str]) -> None:
    for key in JOB_PROVENANCE_STR_KEYS:
        if key in doc:
            val = doc[key]
            if not _is_str(val) or not IDENTIFIER_RE.match(val):
                errors.append(f"{key} must be a valid protocol identifier (1..=128 chars)")
    for key in JOB_PROVENANCE_INT_KEYS:
        if key in doc:
            val = doc[key]
            if not _is_int(val) or val < 1 or val > U64_MAX:
                errors.append(f"{key} must be an integer in 1..={U64_MAX}")
    has_source_id = "source_delivery_id" in doc
    has_source_ver = "source_version" in doc
    if has_source_id != has_source_ver:
        errors.append("source_delivery_id and source_version must be provided together")


def validate_job(doc: Any) -> list[str]:
    """Validate a decoded JSON document against contracts/runner-v1/job.schema.json."""
    errors: list[str] = []
    if not isinstance(doc, dict):
        return ["job must be a JSON object"]
    try:
        _validate_json_tree(doc)
    except ValueError as exc:
        return [str(exc)]

    unknown = sorted(set(doc.keys()) - JOB_ALLOWED_KEYS)
    if unknown:
        errors.append(f"unknown top-level job field(s): {', '.join(unknown)}")

    missing = sorted(JOB_REQUIRED_KEYS - set(doc.keys()))
    if missing:
        errors.append(f"missing required job field(s): {', '.join(missing)}")

    if "schema_version" in doc:
        if not _is_int(doc["schema_version"]) or doc["schema_version"] != SCHEMA_VERSION:
            errors.append(f"schema_version must equal {SCHEMA_VERSION}")

    if "job_id" in doc:
        if not _is_str(doc["job_id"]) or not IDENTIFIER_RE.match(doc["job_id"]):
            errors.append("job_id must be a valid identifier (1..=128 safe ASCII chars)")

    if "runner_kind" in doc:
        if not _is_str(doc["runner_kind"]) or not RUNNER_KIND_RE.match(doc["runner_kind"]):
            errors.append("runner_kind must match ^[a-z0-9][a-z0-9_-]{1,63}$")

    if "params" in doc and not isinstance(doc["params"], dict):
        errors.append("params must be a JSON object")

    if "timeout_secs" in doc:
        t = doc["timeout_secs"]
        if not _is_int(t) or t < 1 or t > 86_400:
            errors.append("timeout_secs must be an integer in 1..=86400")

    if "resource_limits" in doc:
        limits = doc["resource_limits"]
        if not isinstance(limits, dict):
            errors.append("resource_limits must be a JSON object")
        else:
            unk_l = sorted(set(limits.keys()) - RESOURCE_LIMIT_ALLOWED_KEYS)
            if unk_l:
                errors.append(f"unknown resource_limits field(s): {', '.join(unk_l)}")
            miss_l = sorted(RESOURCE_LIMIT_REQUIRED_KEYS - set(limits.keys()))
            if miss_l:
                errors.append(f"missing required resource_limits field(s): {', '.join(miss_l)}")
            if "max_memory_mb" in limits:
                v = limits["max_memory_mb"]
                if not _is_int(v) or v < 16 or v > 1_048_576:
                    errors.append("resource_limits.max_memory_mb must be an integer in 16..=1048576")
            if "max_cpus" in limits:
                v = limits["max_cpus"]
                if not _is_number(v) or v <= 0 or v > 1024:
                    errors.append("resource_limits.max_cpus must be a number in (0, 1024]")
            if "max_output_bytes" in limits:
                v = limits["max_output_bytes"]
                if not _is_int(v) or v < 1024 or v > MAX_ARTIFACT_BYTES:
                    errors.append(
                        f"resource_limits.max_output_bytes must be an integer in 1024..={MAX_ARTIFACT_BYTES}"
                    )
            if "network" in limits:
                v = limits["network"]
                if not _is_str(v) or v not in NETWORK_POLICIES:
                    errors.append("resource_limits.network must be 'none' or 'restricted'")

    if "input_content_sha256" in doc:
        v = doc["input_content_sha256"]
        if not _is_str(v) or not SHA256_RE.match(v):
            errors.append("input_content_sha256 must be 64 lowercase hex characters")

    _validate_provenance(doc, errors)
    return errors


def validate_result(doc: Any, *, verify_digest: bool = True) -> list[str]:
    """Validate a decoded JSON document against contracts/runner-v1/result.schema.json."""
    errors: list[str] = []
    if not isinstance(doc, dict):
        return ["result must be a JSON object"]
    try:
        _validate_json_tree(doc)
    except ValueError as exc:
        return [str(exc)]

    unknown = sorted(set(doc.keys()) - RESULT_ALLOWED_KEYS)
    if unknown:
        errors.append(f"unknown top-level result field(s): {', '.join(unknown)}")

    missing = sorted(RESULT_REQUIRED_KEYS - set(doc.keys()))
    if missing:
        errors.append(f"missing required result field(s): {', '.join(missing)}")

    if "schema_version" in doc:
        if not _is_int(doc["schema_version"]) or doc["schema_version"] != SCHEMA_VERSION:
            errors.append(f"schema_version must equal {SCHEMA_VERSION}")

    if "job_id" in doc:
        if not _is_str(doc["job_id"]) or not IDENTIFIER_RE.match(doc["job_id"]):
            errors.append("job_id must be a valid identifier")

    if "runner_kind" in doc:
        if not _is_str(doc["runner_kind"]) or not RUNNER_KIND_RE.match(doc["runner_kind"]):
            errors.append("runner_kind must match ^[a-z0-9][a-z0-9_-]{1,63}$")

    if "ok" in doc and not _is_bool(doc["ok"]):
        errors.append("ok must be a boolean")

    if "trusted_execution" in doc and not _is_bool(doc["trusted_execution"]):
        errors.append("trusted_execution must be a boolean")

    verdict = doc.get("verdict")
    if "verdict" in doc:
        if not _is_str(verdict) or verdict not in VERDICTS:
            errors.append(f"verdict must be one of {sorted(VERDICTS)}")

    failure_class = doc.get("failure_class")
    if "failure_class" in doc:
        if failure_class is not None and (
            not _is_str(failure_class) or failure_class not in FAILURE_CLASSES
        ):
            errors.append("failure_class must be null or a valid failure class enum")

    for digest_key in ("config_sha256", "result_sha256"):
        if digest_key in doc:
            v = doc[digest_key]
            if not _is_str(v) or not SHA256_RE.match(v):
                errors.append(f"{digest_key} must be 64 lowercase hex characters")

    metrics_ok = False
    if "metrics" in doc:
        metrics = doc["metrics"]
        if not isinstance(metrics, dict):
            errors.append("metrics must be a JSON object")
        else:
            metrics_ok = True
            if "duration_ms" not in metrics:
                errors.append("metrics.duration_ms is required")
            else:
                dur = metrics["duration_ms"]
                if not _is_int(dur) or dur < 0 or dur > U64_MAX:
                    errors.append(f"metrics.duration_ms must be an integer in 0..={U64_MAX}")
            for k, v in metrics.items():
                if k == "duration_ms":
                    continue
                if not _is_number(v):
                    errors.append(f"metrics.{k} must be a finite number")

    artifacts_ok = False
    if "artifacts" in doc:
        artifacts = doc["artifacts"]
        if not isinstance(artifacts, list):
            errors.append("artifacts must be a JSON array")
        else:
            artifacts_ok = True
            if len(artifacts) > MAX_ARTIFACTS:
                errors.append(f"artifacts length exceeds maximum {MAX_ARTIFACTS}")
            seen_names: set[str] = set()
            for idx, item in enumerate(artifacts):
                if not isinstance(item, dict):
                    errors.append(f"artifacts[{idx}] must be an object")
                    continue
                unk_a = sorted(set(item.keys()) - ARTIFACT_REQUIRED_KEYS)
                if unk_a:
                    errors.append(f"artifacts[{idx}] has unknown field(s): {', '.join(unk_a)}")
                miss_a = sorted(ARTIFACT_REQUIRED_KEYS - set(item.keys()))
                if miss_a:
                    errors.append(f"artifacts[{idx}] missing field(s): {', '.join(miss_a)}")
                if "name" in item:
                    name = item["name"]
                    if (
                        not _is_str(name)
                        or not (1 <= len(name) <= 255)
                        or not ARTIFACT_NAME_RE.match(name)
                    ):
                        errors.append(
                            f"artifacts[{idx}].name must be a safe relative path without '..' or leading '/'"
                        )
                    elif name in seen_names:
                        errors.append(f"artifacts[{idx}].name duplicates '{name}'")
                    else:
                        seen_names.add(name)
                if "sha256" in item:
                    s = item["sha256"]
                    if not _is_str(s) or not SHA256_RE.match(s):
                        errors.append(f"artifacts[{idx}].sha256 must be 64 lowercase hex characters")
                if "bytes" in item:
                    b = item["bytes"]
                    if not _is_int(b) or b < 0 or b > MAX_ARTIFACT_BYTES:
                        errors.append(
                            f"artifacts[{idx}].bytes must be an integer in 0..={MAX_ARTIFACT_BYTES}"
                        )
                if "media_type" in item:
                    mt = item["media_type"]
                    if (
                        not _is_str(mt)
                        or not (3 <= len(mt) <= 127)
                        or not MEDIA_TYPE_RE.match(mt)
                    ):
                        errors.append(f"artifacts[{idx}].media_type must be a valid MIME media type")

    if "diagnostics" in doc:
        diag = doc["diagnostics"]
        if not _is_str(diag) or len(diag) > MAX_DIAGNOSTICS_LEN:
            errors.append(f"diagnostics must be a string with length <= {MAX_DIAGNOSTICS_LEN}")

    if "summary" in doc and not isinstance(doc["summary"], dict):
        errors.append("summary must be a JSON object")

    _validate_provenance(doc, errors)

    # Strict verdict invariants aligned with ProofMesh-Verifier
    ok = doc.get("ok")
    trusted = doc.get("trusted_execution")
    if verdict == "passed":
        if ok is not True:
            errors.append("verdict='passed' requires ok=true")
        if failure_class is not None:
            errors.append("verdict='passed' requires failure_class=null")
        if trusted is not True:
            errors.append("verdict='passed' requires trusted_execution=true")
    elif verdict == "not_run":
        if ok is not False:
            errors.append("verdict='not_run' requires ok=false")
        if failure_class is not None:
            errors.append("verdict='not_run' requires failure_class=null")
        if trusted is not False:
            errors.append("verdict='not_run' requires trusted_execution=false")
    elif verdict == "failed":
        if ok is not False:
            errors.append("verdict='failed' requires ok=false")
        if failure_class != "proof_rejected":
            errors.append("verdict='failed' requires failure_class='proof_rejected'")
        if trusted is not True:
            errors.append("verdict='failed' requires trusted_execution=true")
    elif verdict == "infra_fault":
        if ok is not False:
            errors.append("verdict='infra_fault' requires ok=false")
        if failure_class not in INFRA_FAILURE_CLASSES:
            errors.append(
                "verdict='infra_fault' requires failure_class in "
                "['resource_limit', 'timeout', 'environment', 'invalid_input']"
            )

    if verify_digest and not errors and metrics_ok and artifacts_ok:
        expected_digest = compute_result_sha256(doc)
        if doc["result_sha256"] != expected_digest:
            errors.append(
                f"result_sha256 mismatch: expected {expected_digest}, got {doc['result_sha256']}"
            )

    return errors


def _truncate_diagnostics(text: str) -> str:
    safe = text.encode("utf-8", errors="replace").decode("utf-8")
    if len(safe) <= MAX_DIAGNOSTICS_LEN:
        return safe
    suffix = "... [truncated]"
    return safe[: MAX_DIAGNOSTICS_LEN - len(suffix)] + suffix


def _atomic_write_bytes(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=".runner-tmp-", dir=str(path.parent))
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _format_json_lf(obj: Any) -> bytes:
    return (
        json.dumps(obj, indent=2, ensure_ascii=False, allow_nan=False) + "\n"
    ).encode("utf-8")


def _build_sieve(limit: int, deadline: float) -> bytearray:
    sieve = bytearray(b"\x01") * (limit + 1)
    if limit >= 0:
        sieve[0] = 0
    if limit >= 1:
        sieve[1] = 0
    bound = math.isqrt(limit)
    for p in range(2, bound + 1):
        if (p & 255) == 0 and time.monotonic() >= deadline:
            raise _TimeoutExceeded(f"sieve exceeded timeout before p={p}")
        if sieve[p]:
            start = p * p
            count = ((limit - start) // p) + 1
            sieve[start : limit + 1 : p] = bytes(count)
    return sieve


def _run_lab_probe(
    params: dict[str, Any],
    config_sha256: str,
    deadline: float,
    max_output_bytes: int,
) -> tuple[bool, str, str | None, bool, dict[str, Any], dict[str, Any], list[tuple[str, bytes, str]], str]:
    mode = params.get("mode", "even_goldbach_range")
    if not _is_str(mode):
        raise _InvalidParamsError("lab_probe params.mode must be a string")

    if mode == "delay_probe":
        allowed = {"mode", "delay_ms"}
        unknown = sorted(set(params.keys()) - allowed)
        if unknown:
            raise _InvalidParamsError(f"delay_probe unknown param(s): {', '.join(unknown)}")
        delay_ms = params.get("delay_ms")
        if not _is_int(delay_ms) or delay_ms < 0 or delay_ms > 300_000:
            raise _InvalidParamsError("delay_probe params.delay_ms must be an integer in 0..=300000")
        target = time.monotonic() + (delay_ms / 1000.0)
        while True:
            now = time.monotonic()
            if now >= deadline:
                raise _TimeoutExceeded(f"delay_probe exceeded timeout_secs while awaiting {delay_ms}ms")
            if now >= target:
                break
            time.sleep(min(0.025, target - now, max(0.0, deadline - now)))
        summary = {"mode": "delay_probe", "delay_ms": delay_ms, "evidence_level": "observation"}
        metrics = {"delay_target_ms": delay_ms}
        diagnostics = (
            f"lab_probe delay_probe completed {delay_ms}ms without timeout "
            "(execution-only; does not set PM verification_status=verified)"
        )
        return True, "passed", None, True, metrics, summary, [], diagnostics

    if mode != "even_goldbach_range":
        raise _InvalidParamsError(
            f"unsupported lab_probe mode {mode!r}; expected 'even_goldbach_range' or 'delay_probe'"
        )

    allowed = {"mode", "start_even", "end_even", "step", "require_min_representations"}
    unknown = sorted(set(params.keys()) - allowed)
    if unknown:
        raise _InvalidParamsError(f"even_goldbach_range unknown param(s): {', '.join(unknown)}")

    start_even = params.get("start_even")
    end_even = params.get("end_even")
    step = params.get("step", 2)
    req_min = params.get("require_min_representations", 1)

    if not _is_int(start_even) or start_even < 4 or start_even > MAX_PROBE_BOUND or (start_even % 2) != 0:
        raise _InvalidParamsError(f"start_even must be an even integer in 4..={MAX_PROBE_BOUND}")
    if not _is_int(end_even) or end_even < start_even or end_even > MAX_PROBE_BOUND or (end_even % 2) != 0:
        raise _InvalidParamsError(
            f"end_even must be an even integer in {start_even}..={MAX_PROBE_BOUND}"
        )
    if not _is_int(step) or step < 2 or step > MAX_PROBE_BOUND or (step % 2) != 0:
        raise _InvalidParamsError(f"step must be an even integer in 2..={MAX_PROBE_BOUND}")
    if not _is_int(req_min) or req_min < 1 or req_min > MAX_PROBE_BOUND:
        raise _InvalidParamsError(
            f"require_min_representations must be an integer in 1..={MAX_PROBE_BOUND}"
        )

    sieve = _build_sieve(end_even, deadline)
    primes = [i for i in range(2, end_even + 1) if sieve[i]]

    samples: list[dict[str, Any]] = []
    passed_count = 0
    failed_count = 0
    first_counterexample: int | None = None
    first_counterexample_reps: int | None = None
    min_reps: int | None = None

    for idx, n in enumerate(range(start_even, end_even + 1, step)):
        if (idx & 15) == 0 and time.monotonic() >= deadline:
            raise _TimeoutExceeded(f"even_goldbach_range exceeded timeout at n={n}")
        half = n // 2
        reps = 0
        first_witness: list[int] | None = None
        for p in primes:
            if p > half:
                break
            q = n - p
            if sieve[q]:
                reps += 1
                if first_witness is None:
                    first_witness = [p, q]
        satisfied = reps >= req_min
        if satisfied:
            passed_count += 1
        else:
            failed_count += 1
            if first_counterexample is None:
                first_counterexample = n
                first_counterexample_reps = reps
        if min_reps is None or reps < min_reps:
            min_reps = reps
        samples.append(
            {
                "n": n,
                "representations": reps,
                "witness": first_witness,
                "satisfied": satisfied,
            }
        )

    all_satisfied = failed_count == 0
    checked_count = len(samples)
    summary = {
        "mode": "even_goldbach_range",
        "start_even": start_even,
        "end_even": end_even,
        "step": step,
        "require_min_representations": req_min,
        "all_satisfied": all_satisfied,
        "first_counterexample": first_counterexample,
        "evidence_level": "numerical",
    }
    metrics: dict[str, Any] = {
        "checked_count": checked_count,
        "passed_count": passed_count,
        "failed_count": failed_count,
        "min_representations": min_reps if min_reps is not None else 0,
    }
    report_payload = {
        "schema_version": SCHEMA_VERSION,
        "mode": "even_goldbach_range",
        "config_sha256": config_sha256,
        "start_even": start_even,
        "end_even": end_even,
        "step": step,
        "require_min_representations": req_min,
        "all_satisfied": all_satisfied,
        "first_counterexample": first_counterexample,
        "samples": samples,
    }
    report_bytes = _format_json_lf(report_payload)
    if len(report_bytes) > max_output_bytes:
        raise _ResourceLimitExceeded(
            f"probe-report.json ({len(report_bytes)} bytes) exceeds max_output_bytes ({max_output_bytes})"
        )

    artifacts = [("probe-report.json", report_bytes, "application/json")]
    if all_satisfied:
        diagnostics = (
            f"lab_probe even_goldbach_range satisfied for {checked_count} sample(s) "
            f"in [{start_even}, {end_even}] (execution-only; does not set PM verification_status=verified)"
        )
        return True, "passed", None, True, metrics, summary, artifacts, diagnostics

    diagnostics = (
        f"lab_probe even_goldbach_range rejected: counterexample n={first_counterexample} "
        f"had {first_counterexample_reps} < {req_min} representations"
    )
    return False, "failed", "proof_rejected", True, metrics, summary, artifacts, diagnostics


def _run_lean4_dry_run(
    params: dict[str, Any],
    config_sha256: str,
    max_output_bytes: int,
) -> tuple[bool, str, str | None, bool, dict[str, Any], dict[str, Any], list[tuple[str, bytes, str]], str]:
    entrypoint = params.get("entrypoint")
    if (
        not _is_str(entrypoint)
        or not (1 <= len(entrypoint) <= 255)
        or not ARTIFACT_NAME_RE.match(entrypoint)
    ):
        raise _InvalidParamsError(
            "lean4 params.entrypoint must be a safe relative path without '..' or leading '/'"
        )

    toolchain = params.get("toolchain", "unspecified")
    if not _is_str(toolchain) or not (1 <= len(toolchain) <= 128):
        raise _InvalidParamsError("lean4 params.toolchain must be a non-empty string (<=128 chars)")

    capability = params.get("capability", "lean4:l1")
    if not _is_str(capability) or not IDENTIFIER_RE.match(capability):
        raise _InvalidParamsError("lean4 params.capability must be a valid identifier")

    check_axioms = params.get("check_axioms", True)
    if not _is_bool(check_axioms):
        raise _InvalidParamsError("lean4 params.check_axioms must be a boolean")

    forbid_sorry = params.get("forbid_sorry", True)
    if not _is_bool(forbid_sorry):
        raise _InvalidParamsError("lean4 params.forbid_sorry must be a boolean")

    source = params.get("source", "")
    if not _is_str(source):
        raise _InvalidParamsError("lean4 params.source must be a string")
    source_bytes = source.encode("utf-8")
    if len(source_bytes) > max_output_bytes:
        raise _ResourceLimitExceeded(
            f"lean4 params.source ({len(source_bytes)} bytes) exceeds max_output_bytes ({max_output_bytes})"
        )

    imports = params.get("imports", [])
    if not isinstance(imports, list) or len(imports) > 64:
        raise _InvalidParamsError("lean4 params.imports must be a list of at most 64 module names")
    for idx, mod in enumerate(imports):
        if not _is_str(mod) or not (1 <= len(mod) <= 128) or not LEAN_IMPORT_RE.match(mod):
            raise _InvalidParamsError(f"lean4 params.imports[{idx}] is not a valid Lean module name")

    source_sha256 = sha256_bytes(source_bytes)
    sorry_tokens = len(re.findall(r"\bsorry\b", source))

    summary = {
        "mode": "offline_dry_run",
        "entrypoint": entrypoint,
        "toolchain": toolchain,
        "capability": capability,
        "check_axioms": check_axioms,
        "forbid_sorry": forbid_sorry,
        "source_sha256": source_sha256,
        "compiler_executed": False,
    }
    metrics = {
        "source_bytes": len(source_bytes),
        "sorry_tokens_detected": sorry_tokens,
    }
    dryrun_payload = {
        "schema_version": SCHEMA_VERSION,
        "mode": "offline_dry_run",
        "config_sha256": config_sha256,
        "entrypoint": entrypoint,
        "toolchain": toolchain,
        "capability": capability,
        "check_axioms": check_axioms,
        "forbid_sorry": forbid_sorry,
        "imports": imports,
        "source_sha256": source_sha256,
        "source_bytes": len(source_bytes),
        "sorry_tokens_detected": sorry_tokens,
        "compiler_executed": False,
    }
    dryrun_bytes = _format_json_lf(dryrun_payload)
    if len(dryrun_bytes) > max_output_bytes:
        raise _ResourceLimitExceeded(
            f"lean4-dryrun.json ({len(dryrun_bytes)} bytes) exceeds max_output_bytes ({max_output_bytes})"
        )

    artifacts = [("lean4-dryrun.json", dryrun_bytes, "application/json")]
    diagnostics = (
        "lean4 offline contract dry-run: inputs validated; no Lean 4 compiler executed "
        "(verdict=not_run, trusted_execution=false)"
    )
    # Security invariant: offline dry-run NEVER forges verdict="passed" or trusted_execution=true.
    return False, "not_run", None, False, metrics, summary, artifacts, diagnostics


def _extract_valid_provenance(job: dict[str, Any]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key in JOB_PROVENANCE_STR_KEYS:
        val = job.get(key)
        if _is_str(val) and IDENTIFIER_RE.match(val):
            out[key] = val
    for key in JOB_PROVENANCE_INT_KEYS:
        val = job.get(key)
        if _is_int(val) and 1 <= val <= U64_MAX:
            out[key] = val
    if ("source_delivery_id" in out) != ("source_version" in out):
        out.pop("source_delivery_id", None)
        out.pop("source_version", None)
    return out


def _finalize_result(
    *,
    job_id: str,
    runner_kind: str,
    ok: bool,
    verdict: str,
    failure_class: str | None,
    trusted_execution: bool,
    config_sha256: str,
    duration_ms: int,
    extra_metrics: dict[str, Any],
    artifacts: list[dict[str, Any]],
    diagnostics: str,
    provenance: dict[str, Any],
    summary: dict[str, Any] | None = None,
) -> dict[str, Any]:
    metrics: dict[str, Any] = {"duration_ms": max(0, int(duration_ms))}
    for key, val in extra_metrics.items():
        if key != "duration_ms":
            metrics[key] = val
    sorted_artifacts = sorted(artifacts, key=lambda item: item["name"])
    result: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "job_id": job_id,
        "runner_kind": runner_kind,
        "ok": ok,
        "verdict": verdict,
        "failure_class": failure_class,
        "trusted_execution": trusted_execution,
        "config_sha256": config_sha256,
        "result_sha256": "0" * 64,
        "metrics": metrics,
        "artifacts": sorted_artifacts,
        "diagnostics": _truncate_diagnostics(diagnostics),
    }
    if summary is not None:
        result["summary"] = summary
    result.update(provenance)
    result["result_sha256"] = compute_result_sha256(result)
    self_errors = validate_result(result, verify_digest=True)
    if self_errors:
        raise RuntimeError(f"internal contract error generating result: {'; '.join(self_errors)}")
    return result


def _build_artifact_descriptors(
    pending: list[tuple[str, bytes, str]],
) -> tuple[list[dict[str, Any]], int]:
    descriptors: list[dict[str, Any]] = []
    total_bytes = 0
    for name, data, media_type in sorted(pending, key=lambda item: item[0]):
        if not ARTIFACT_NAME_RE.match(name) or len(name) > 255:
            raise RuntimeError(f"unsafe artifact path rejected: {name!r}")
        total_bytes += len(data)
        descriptors.append(
            {
                "name": name,
                "sha256": sha256_bytes(data),
                "bytes": len(data),
                "media_type": media_type,
            }
        )
    return descriptors, total_bytes


def _write_artifacts(
    artifacts_dir: Path,
    pending: list[tuple[str, bytes, str]],
) -> list[Path]:
    if artifacts_dir.is_symlink():
        raise RuntimeError(f"artifacts_dir must not be a symlink: {artifacts_dir}")
    if artifacts_dir.exists() and not artifacts_dir.is_dir():
        raise RuntimeError(f"artifacts_dir is not a directory: {artifacts_dir}")
    artifacts_dir.mkdir(parents=True, exist_ok=True)
    if artifacts_dir.is_symlink():
        raise RuntimeError(f"artifacts_dir must not be a symlink: {artifacts_dir}")
    base_dir = artifacts_dir.resolve(strict=True)
    if base_dir.is_symlink() or not base_dir.is_dir():
        raise RuntimeError(f"resolved artifacts_dir is not a real directory: {base_dir}")

    ordered = sorted(pending, key=lambda item: item[0])
    # Phase 1: validate every component from base_dir to target without following symlinks.
    validated_targets: list[tuple[Path, bytes]] = []
    for name, data, _ in ordered:
        if not ARTIFACT_NAME_RE.match(name) or len(name) > 255:
            raise RuntimeError(f"unsafe artifact path rejected: {name!r}")
        parts = name.split("/")
        current = base_dir
        for idx, part in enumerate(parts):
            current = current / part
            if current.is_symlink():
                raise RuntimeError(f"symlink rejected in artifact path: {name!r}")
            is_last = idx == len(parts) - 1
            if not is_last:
                if current.exists() and not current.is_dir():
                    raise RuntimeError(f"non-directory component in artifact path: {name!r}")
            else:
                if current.exists() and current.is_dir():
                    raise RuntimeError(f"artifact target is an existing directory: {name!r}")
        resolved_target = current.resolve(strict=False)
        if resolved_target == base_dir or not resolved_target.is_relative_to(base_dir):
            raise RuntimeError(f"artifact path escaped artifacts_dir: {name!r}")
        validated_targets.append((current, data))

    # Phase 2: create missing subdirectories safely (re-checking symlinks) and write atomically.
    written_paths: list[Path] = []
    for target, data in validated_targets:
        rel_parts = target.relative_to(base_dir).parts
        cur = base_dir
        for part in rel_parts[:-1]:
            cur = cur / part
            if cur.is_symlink():
                raise RuntimeError(f"symlink rejected in artifact parent: {cur}")
            if not cur.exists():
                cur.mkdir()
            if cur.is_symlink() or not cur.is_dir():
                raise RuntimeError(f"artifact parent is not a real directory: {cur}")
        if target.is_symlink():
            raise RuntimeError(f"symlink rejected at artifact target: {target}")
        resolved_parent = target.parent.resolve(strict=True)
        if resolved_parent != base_dir and not resolved_parent.is_relative_to(base_dir):
            raise RuntimeError(f"artifact parent escaped artifacts_dir: {target}")
        resolved_target = target.resolve(strict=False)
        if resolved_target == base_dir or not resolved_target.is_relative_to(base_dir):
            raise RuntimeError(f"artifact target escaped artifacts_dir: {target}")
        _atomic_write_bytes(target, data)
        written_paths.append(target)
    return written_paths


def execute_job_file(
    job_path: Path,
    out_path: Path,
    artifacts_dir: Path | None = None,
) -> int:
    """Execute a job JSON file, write a contract-valid result JSON, and return exit code."""
    started = time.monotonic()

    def elapsed_ms() -> int:
        return int((time.monotonic() - started) * 1000)

    def emit_error(
        *,
        job_id: str,
        runner_kind: str,
        failure_class: str,
        config_sha256: str,
        diagnostics: str,
        provenance: dict[str, Any],
        exit_code: int,
    ) -> int:
        result = _finalize_result(
            job_id=job_id,
            runner_kind=runner_kind,
            ok=False,
            verdict="infra_fault",
            failure_class=failure_class,
            trusted_execution=False,
            config_sha256=config_sha256,
            duration_ms=elapsed_ms(),
            extra_metrics={},
            artifacts=[],
            diagnostics=diagnostics,
            provenance=provenance,
        )
        _atomic_write_bytes(out_path, _format_json_lf(result))
        return exit_code

    try:
        raw_bytes, size_exceeded = _read_bounded_bytes(job_path, MAX_JOB_FILE_BYTES)
    except OSError as exc:
        return emit_error(
            job_id="invalid-job",
            runner_kind="unknown",
            failure_class="invalid_input",
            config_sha256=sha256_bytes(b""),
            diagnostics=f"failed to read job file: {exc}",
            provenance={},
            exit_code=EXIT_INVALID_INPUT,
        )

    raw_sha = sha256_bytes(raw_bytes)
    if size_exceeded:
        return emit_error(
            job_id="invalid-job",
            runner_kind="unknown",
            failure_class="invalid_input",
            config_sha256=raw_sha,
            diagnostics=f"job file exceeds maximum size {MAX_JOB_FILE_BYTES} bytes",
            provenance={},
            exit_code=EXIT_INVALID_INPUT,
        )

    try:
        doc = loads_strict_json(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, UnicodeEncodeError, ValueError, RecursionError) as exc:
        return emit_error(
            job_id="invalid-job",
            runner_kind="unknown",
            failure_class="invalid_input",
            config_sha256=raw_sha,
            diagnostics=f"invalid job JSON: {exc}",
            provenance={},
            exit_code=EXIT_INVALID_INPUT,
        )

    safe_job_id = (
        doc["job_id"]
        if isinstance(doc, dict)
        and _is_str(doc.get("job_id"))
        and IDENTIFIER_RE.match(doc["job_id"])
        else "invalid-job"
    )
    safe_runner_kind = (
        doc["runner_kind"]
        if isinstance(doc, dict)
        and _is_str(doc.get("runner_kind"))
        and RUNNER_KIND_RE.match(doc["runner_kind"])
        else "unknown"
    )
    provenance = _extract_valid_provenance(doc) if isinstance(doc, dict) else {}

    job_errors = validate_job(doc)
    if job_errors:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=safe_runner_kind,
            failure_class="invalid_input",
            config_sha256=raw_sha,
            diagnostics=f"job schema validation failed: {'; '.join(job_errors)}",
            provenance=provenance,
            exit_code=EXIT_INVALID_INPUT,
        )

    try:
        config_sha256 = compute_config_sha256(doc)
    except (UnicodeEncodeError, ValueError, RecursionError) as exc:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=safe_runner_kind,
            failure_class="invalid_input",
            config_sha256=raw_sha,
            diagnostics=f"failed to canonicalize job config: {exc}",
            provenance=provenance,
            exit_code=EXIT_INVALID_INPUT,
        )
    deadline = started + float(doc["timeout_secs"])
    max_output_bytes = int(doc["resource_limits"]["max_output_bytes"])
    runner_kind = doc["runner_kind"]

    if runner_kind not in ("lab_probe", "lean4"):
        return emit_error(
            job_id=safe_job_id,
            runner_kind=runner_kind,
            failure_class="environment",
            config_sha256=config_sha256,
            diagnostics=(
                f"runner_kind '{runner_kind}' is schema-valid but not implemented by "
                "reference_runner.py (built-in kinds: 'lab_probe', 'lean4')"
            ),
            provenance=provenance,
            exit_code=EXIT_INFRA_FAULT,
        )

    try:
        if runner_kind == "lab_probe":
            ok, verdict, failure_class, trusted, extra_metrics, summary, pending_artifacts, diagnostics = (
                _run_lab_probe(doc["params"], config_sha256, deadline, max_output_bytes)
            )
        else:
            ok, verdict, failure_class, trusted, extra_metrics, summary, pending_artifacts, diagnostics = (
                _run_lean4_dry_run(doc["params"], config_sha256, max_output_bytes)
            )
    except _InvalidParamsError as exc:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=runner_kind,
            failure_class="invalid_input",
            config_sha256=config_sha256,
            diagnostics=str(exc),
            provenance=provenance,
            exit_code=EXIT_INVALID_INPUT,
        )
    except _TimeoutExceeded as exc:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=runner_kind,
            failure_class="timeout",
            config_sha256=config_sha256,
            diagnostics=str(exc),
            provenance=provenance,
            exit_code=EXIT_TIMEOUT,
        )
    except _ResourceLimitExceeded as exc:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=runner_kind,
            failure_class="resource_limit",
            config_sha256=config_sha256,
            diagnostics=str(exc),
            provenance=provenance,
            exit_code=EXIT_INFRA_FAULT,
        )

    artifact_descriptors: list[dict[str, Any]] = []
    artifact_total_bytes = 0
    if artifacts_dir is not None and pending_artifacts:
        try:
            artifact_descriptors, artifact_total_bytes = _build_artifact_descriptors(
                pending_artifacts
            )
        except RuntimeError as exc:
            return emit_error(
                job_id=safe_job_id,
                runner_kind=runner_kind,
                failure_class="environment",
                config_sha256=config_sha256,
                diagnostics=f"artifact preparation failed: {exc}",
                provenance=provenance,
                exit_code=EXIT_INFRA_FAULT,
            )

    result = _finalize_result(
        job_id=safe_job_id,
        runner_kind=runner_kind,
        ok=ok,
        verdict=verdict,
        failure_class=failure_class,
        trusted_execution=trusted,
        config_sha256=config_sha256,
        duration_ms=elapsed_ms(),
        extra_metrics=extra_metrics,
        artifacts=artifact_descriptors,
        diagnostics=diagnostics,
        provenance=provenance,
        summary=summary,
    )
    result_bytes = _format_json_lf(result)
    # Enforce combined artifact + result output budget BEFORE touching artifacts_dir on disk.
    if artifact_total_bytes + len(result_bytes) > max_output_bytes:
        return emit_error(
            job_id=safe_job_id,
            runner_kind=runner_kind,
            failure_class="resource_limit",
            config_sha256=config_sha256,
            diagnostics=(
                f"combined output ({artifact_total_bytes + len(result_bytes)} bytes) exceeds "
                f"max_output_bytes ({max_output_bytes})"
            ),
            provenance=provenance,
            exit_code=EXIT_INFRA_FAULT,
        )

    if artifacts_dir is not None and pending_artifacts:
        try:
            _write_artifacts(artifacts_dir, pending_artifacts)
        except (OSError, RuntimeError) as exc:
            return emit_error(
                job_id=safe_job_id,
                runner_kind=runner_kind,
                failure_class="environment",
                config_sha256=config_sha256,
                diagnostics=f"failed to write artifacts: {exc}",
                provenance=provenance,
                exit_code=EXIT_INFRA_FAULT,
            )

    _atomic_write_bytes(out_path, result_bytes)
    if verdict in ("passed", "not_run"):
        return EXIT_OK
    if verdict == "failed":
        return EXIT_FAILED
    return EXIT_INFRA_FAULT


def _cmd_validate_job(path: Path) -> int:
    try:
        raw, size_exceeded = _read_bounded_bytes(path, MAX_JOB_FILE_BYTES)
        if size_exceeded:
            print(
                f"INVALID job ({path}): file exceeds maximum size {MAX_JOB_FILE_BYTES} bytes",
                file=sys.stderr,
            )
            return EXIT_INVALID_INPUT
        doc = loads_strict_json(raw.decode("utf-8"))
        errors = validate_job(doc)
        if errors:
            print(f"INVALID job ({path}): {'; '.join(errors)}", file=sys.stderr)
            return EXIT_INVALID_INPUT
        digest = compute_config_sha256(doc)
    except (OSError, UnicodeDecodeError, UnicodeEncodeError, ValueError, RecursionError) as exc:
        print(f"INVALID job ({path}): {exc}", file=sys.stderr)
        return EXIT_INVALID_INPUT
    print(f"OK: {path} (config_sha256={digest})")
    return EXIT_OK


def _cmd_validate_result(path: Path, skip_digest: bool) -> int:
    try:
        raw, size_exceeded = _read_bounded_bytes(path, MAX_JOB_FILE_BYTES)
        if size_exceeded:
            print(
                f"INVALID result ({path}): file exceeds maximum size {MAX_JOB_FILE_BYTES} bytes",
                file=sys.stderr,
            )
            return EXIT_INVALID_INPUT
        doc = loads_strict_json(raw.decode("utf-8"))
        errors = validate_result(doc, verify_digest=not skip_digest)
        if errors:
            print(f"INVALID result ({path}): {'; '.join(errors)}", file=sys.stderr)
            return EXIT_INVALID_INPUT
    except (OSError, UnicodeDecodeError, UnicodeEncodeError, ValueError, RecursionError) as exc:
        print(f"INVALID result ({path}): {exc}", file=sys.stderr)
        return EXIT_INVALID_INPUT
    print(
        f"OK: {path} (verdict={doc['verdict']}, result_sha256={doc['result_sha256']})"
    )
    return EXIT_OK


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="ProofMesh Lab Runner Contract v1 minimal reference CLI."
    )
    parser.add_argument("--job", type=Path, help="Input job.json path to execute")
    parser.add_argument("--out", type=Path, help="Output result.json path")
    parser.add_argument(
        "--artifacts-dir",
        type=Path,
        default=None,
        help="Optional directory where deterministic runner artifacts are written",
    )
    parser.add_argument(
        "--validate-job",
        type=Path,
        help="Validate a job.json file against Lab Runner Contract v1 and exit",
    )
    parser.add_argument(
        "--validate-result",
        type=Path,
        help="Validate a result.json file against Lab Runner Contract v1 and exit",
    )
    parser.add_argument(
        "--skip-digest",
        action="store_true",
        help="With --validate-result, skip canonical result_sha256 recomputation",
    )
    return parser


def _configure_utf8_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if callable(reconfigure):
            try:
                reconfigure(encoding="utf-8", errors="replace")
            except (OSError, ValueError):
                pass


def main(argv: list[str] | None = None) -> int:
    _configure_utf8_stdio()
    parser = build_parser()
    args = parser.parse_args(argv)

    modes = sum(
        bool(x) for x in (args.job is not None, args.validate_job is not None, args.validate_result is not None)
    )
    if modes != 1:
        parser.error("specify exactly one of (--job --out), --validate-job, or --validate-result")

    if args.validate_job is not None:
        return _cmd_validate_job(args.validate_job)
    if args.validate_result is not None:
        return _cmd_validate_result(args.validate_result, args.skip_digest)

    if args.out is None:
        parser.error("--job requires --out <result.json>")
    return execute_job_file(args.job, args.out, args.artifacts_dir)


if __name__ == "__main__":
    raise SystemExit(main())
