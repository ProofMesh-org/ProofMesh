"""Read authenticated, pool-wide PMEV snapshots without blocking dispatch.

ROUTER_PMEV_POOLS is a JSON object mapping each pool ID to its lane origins.
ROUTER_PMEV_STATS_TOKENS maps each origin to its own lane submit token.
For one origin, ROUTER_PMEV_STATS_TOKEN is sufficient. A sample is a hint
for admission, never a reservation.
"""

from __future__ import annotations

import copy
import http.client
import json
import os
import re
import threading
import time
import urllib.parse
from collections.abc import Callable
from typing import Any

MAX_BYTES = 1_048_576
MAX_ORIGINS = 16
TIMEOUT = 0.8
MAX_AGE_MS = 30_000
_POOL_ID = re.compile(r"[a-zA-Z0-9_.:-]{1,128}")
_COHORT = re.compile(r"[0-9a-f]{64}")
_SHARED = (
    "busy_slots", "total_slots", "queued_trusted_jobs", "queued_draft_jobs",
    "queued_jobs", "leased_jobs",
)


def _now_ms() -> int:
    return time.time_ns() // 1_000_000


def _uint(value: Any) -> bool:
    return type(value) is int and 0 <= value <= 2**63 - 1


def _origin(raw: str) -> str:
    if not isinstance(raw, str) or any(ord(c) <= 32 for c in raw):
        raise ValueError("invalid PMEV stats origin")
    url = urllib.parse.urlsplit(raw)
    if (url.scheme not in {"http", "https"} or not url.hostname
            or url.username is not None or url.path not in ("", "/")
            or url.query or url.fragment or url.port == 0):
        raise ValueError("invalid PMEV stats origin")
    return f"{url.scheme}://{url.netloc.lower()}"


def _unique(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate key in PMEV data")
    return result


def _fetch(origin: str, token: str) -> dict[str, Any]:
    url = urllib.parse.urlsplit(origin)
    transport = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
    conn = transport(url.hostname, url.port, timeout=TIMEOUT)
    try:
        conn.request("GET", "/v1/stats", headers={"Authorization": f"Bearer {token}"})
        with conn.getresponse() as reply:
            if reply.status != 200:
                raise ValueError("unavailable PMEV stats")
            raw = reply.read(MAX_BYTES + 1)
            if len(raw) > MAX_BYTES:
                raise ValueError("oversized PMEV stats")
            return json.loads(raw, object_pairs_hook=_unique)
    finally:
        conn.close()


def _fresh(v: dict[str, Any], now: int) -> bool:
    start, end = v.get("as_of_ms"), v.get("valid_until_ms")
    return (_uint(start) and _uint(end)
            and start <= now < end <= start + MAX_AGE_MS)


def _validate(pool_id: str, report: dict[str, Any], now: int) -> None:
    v = report["pool_v2"]
    if (report["pool_id"] != pool_id or v["pool_id"] != pool_id or not _fresh(v, now)
            or not _COHORT.fullmatch(v["cohort"]) or not _uint(v["shared_free"])
            or type(v["review_ready"]) is not bool or not isinstance(report["workers"], list)
            or not all(_uint(report[k]) for k in _SHARED)
            or report["queued_jobs"] != report["queued_trusted_jobs"] + report["queued_draft_jobs"]
            or report["busy_slots"] + v["shared_free"] > report["total_slots"]):
        raise ValueError("invalid PMEV stats")
    for name in ("l1", "formal_compute"):
        lane = v[name]
        if (not _uint(lane["free"]) or not _uint(lane["members"])
                or lane["free"] > v["shared_free"] or (lane["free"] and not lane["members"])):
            raise ValueError("invalid PMEV availability")
    formal = v["formal_compute"]
    if (formal["free"] > formal["members"] or formal["members"] > v["l1"]["members"]
            or formal["free"] > v["l1"]["free"] or (formal["free"] and not v["review_ready"])):
        raise ValueError("invalid PMEV formal availability")


def _merge(pool_id: str, reports: list[dict[str, Any]], now: int) -> dict[str, Any]:
    """Queue and slot totals are shared, worker details are lane-owned."""
    workers: dict[str, dict[str, Any]] = {}
    timestamps: dict[str, int] = {}
    seen: dict[int, tuple[Any, ...]] = {}
    missing, missing_online, missing_quarantined, truncated = 0, 0, 0, False
    lanes: dict[str, dict[str, Any]] = {}
    for report in reports:
        _validate(pool_id, report, now)
    reports.sort(key=lambda r: r["pool_v2"]["as_of_ms"])
    for index, report in enumerate(reports):
        v = report["pool_v2"]
        shared = (v, *(report[k] for k in _SHARED))
        if seen.setdefault(v["as_of_ms"], shared) != shared:
            raise ValueError("conflicting simultaneous PMEV samples")
        # Aliases of the same lane must not multiply its hidden inventory.
        lane = report.get("details_lane_id")
        if lane is not None and (not isinstance(lane, str) or not lane):
            raise ValueError("invalid PMEV details lane")
        key = f"lane:{lane}" if lane else f"unknown:{index}"
        prior = lanes.get(key)
        if prior and prior["pool_v2"]["as_of_ms"] == v["as_of_ms"] and prior != report:
            raise ValueError("conflicting simultaneous PMEV lane details")
        lanes[key] = report
    for report in sorted(lanes.values(), key=lambda r: r["pool_v2"]["as_of_ms"]):
        v = report["pool_v2"]
        rows = report["workers"]
        total = report.get("total_workers", len(rows))
        online = report.get("online_workers", 0)
        quarantined = report.get("quarantined_workers", 0)
        if (not _uint(total) or not _uint(online) or not _uint(quarantined)
                or max(online, quarantined) > total or total < len(rows)):
            raise ValueError("invalid PMEV worker counts")
        if report.get("details_lane_id") or len(reports) == 1:
            missing += total - len(rows)
            missing_online += min(total - len(rows), max(0, online - sum(
                row.get("ready") is True for row in rows
            )))
            missing_quarantined += min(total - len(rows), max(0, quarantined - sum(
                row.get("quarantined") is True for row in rows
            )))
        elif total > len(rows):
            # With no lane ID, do not claim unseen workers are disjoint.
            truncated = True
        truncated |= bool(report.get("workers_truncated") or report.get("worker_details_truncated"))
        for row in rows:
            worker_id = row["worker_id"]
            if not isinstance(worker_id, str) or not worker_id:
                raise ValueError("invalid PMEV worker ID")
            if worker_id in workers:
                previous = workers[worker_id]
                if (previous.get("member_id") != row.get("member_id")
                        or (timestamps[worker_id] == v["as_of_ms"] and previous != row)):
                    raise ValueError("conflicting PMEV worker details")
            timestamps[worker_id] = v["as_of_ms"]
            workers[worker_id] = row
    result = dict(reports[-1])
    result.pop("details_lane_id", None)
    rows = list(workers.values())
    result.update(
        workers=rows,
        total_workers=len(rows) + missing,
        online_workers=sum(r.get("ready") is True for r in rows) + missing_online,
        quarantined_workers=sum(r.get("quarantined") is True for r in rows) + missing_quarantined,
        worker_details_total=len(rows) + missing,
        worker_details_returned=len(rows),
        workers_truncated=truncated or bool(missing),
        worker_details_truncated=truncated or bool(missing),
        capacity_partial=any(r.get("capacity_partial") is True for r in reports),
    )
    if result["workers_truncated"]:
        result["worker_details_truncation_reason"] = result.get("worker_details_truncation_reason", "row_limit")
    return result


def _bounded(report: dict[str, Any]) -> dict[str, Any]:
    """The Host caps /stats response bytes. Preserve the untrimmed totals."""
    result = dict(report)
    while (size := len(json.dumps(result).encode())) >= MAX_BYTES:
        rows = result["workers"]
        if not rows:
            raise ValueError("oversized PMEV summary")
        count = min(len(rows) - 1, len(rows) * (MAX_BYTES - 1) // size)
        result.update(workers=rows[:count], workers_truncated=True, worker_details_truncated=True,
                      worker_details_returned=count, worker_details_truncation_reason="byte_limit")
    return result


class PoolReader:
    def __init__(self, pools: dict[str, list[str]], token: str | dict[str, str],
                 on_failure: Callable[[], None] | None = None):
        if not pools or not isinstance(pools, dict):
            raise ValueError("PMEV pools require origins and a stats token")
        self._pools: dict[str, tuple[str, ...]] = {}
        assigned: set[str] = set()
        for pool_id, origins in pools.items():
            if (not _POOL_ID.fullmatch(pool_id) or pool_id in (".", "..")
                    or not isinstance(origins, list) or not origins):
                raise ValueError("invalid PMEV pool")
            urls = tuple(dict.fromkeys(_origin(url) for url in origins))
            if assigned.intersection(urls):
                raise ValueError("ambiguous PMEV origin")
            assigned.update(urls)
            self._pools[pool_id] = urls
        if len(assigned) > MAX_ORIGINS:
            raise ValueError("too many PMEV stats origins")
        if isinstance(token, str) and len(assigned) == 1:
            token = {next(iter(assigned)): token}
        if not isinstance(token, dict):
            raise ValueError("multiple PMEV origins require per-lane tokens")
        self._tokens = {_origin(origin): key for origin, key in token.items()}
        if (set(self._tokens) != assigned or len(token) != len(assigned)
                or any(not isinstance(key, str) or not key
                       or any(not 33 <= ord(c) <= 126 for c in key)
                       for key in self._tokens.values())
                or len(set(self._tokens.values())) != len(assigned)):
            raise ValueError("invalid or reused PMEV lane credentials")
        self._inflight = {origin: threading.Lock() for origin in assigned}
        self._cache: dict[str, dict[str, Any]] = {}
        self._on_failure = on_failure
        self._unreported_failure = False
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, name="pmev-stats", daemon=True)

    @classmethod
    def from_env(cls, on_failure: Callable[[], None] | None = None) -> PoolReader | None:
        raw = os.environ.get("ROUTER_PMEV_POOLS", "").strip()
        if not raw:
            return None
        single = os.environ.get("ROUTER_PMEV_STATS_TOKEN", "").strip()
        many = os.environ.get("ROUTER_PMEV_STATS_TOKENS", "").strip()
        if single and many:
            raise ValueError("ambiguous PMEV stats credentials")
        reader = cls(json.loads(raw, object_pairs_hook=_unique),
                     json.loads(many, object_pairs_hook=_unique) if many else single, on_failure)
        reader._thread.start()
        return reader

    def close(self) -> None:
        self._stop.set()
        if self._thread.is_alive():
            self._thread.join(TIMEOUT + 0.5)
        self._cache = {}

    def _run(self) -> None:
        while not self._stop.is_set():
            self.refresh()
            self._stop.wait(1.0)

    def _invalidate(self) -> None:
        # Only the refresh thread calls this. Never perform ledger I/O in
        # snapshot(). Do not resume until the failure watermark is durable.
        self._cache = {}
        self._unreported_failure = True
        if self._on_failure:
            try:
                self._on_failure()
            except Exception:
                return
        self._unreported_failure = False

    def refresh(self) -> None:
        # At most one daemon per origin, even if the peer drip-feeds data or
        # DNS hangs. A late reply can never enter a newer generation.
        results: dict[str, dict[str, Any]] = {}

        def read(origin: str) -> None:
            try:
                results[origin] = _fetch(origin, self._tokens[origin])
            except (OSError, ValueError, http.client.HTTPException, RecursionError):
                pass
            finally:
                self._inflight[origin].release()

        deadline = time.monotonic() + TIMEOUT
        probes = []
        for origin, gate in self._inflight.items():
            if gate.acquire(blocking=False):
                worker = threading.Thread(target=read, args=(origin,), daemon=True)
                worker.start()
                probes.append(worker)
        for worker in probes:
            worker.join(max(0, deadline - time.monotonic()))
        samples = dict(results)
        try:
            generation = {}
            workers: set[str] = set()
            now = _now_ms()
            for pool_id, origins in self._pools.items():
                report = _merge(pool_id, [samples[url] for url in origins], now)
                ids = {row["worker_id"] for row in report["workers"]}
                if workers.intersection(ids):
                    raise ValueError("PMEV worker reported in multiple pools")
                workers.update(ids)
                generation[pool_id] = _bounded(report)
            if self._unreported_failure or any(
                not _fresh(prev["pool_v2"], now) for prev in self._cache.values()
            ):
                self._invalidate()
            if not self._unreported_failure:
                self._cache = generation
        except (ValueError, TypeError, KeyError, AttributeError, RecursionError):
            self._invalidate()

    def has_origin(self, pool_id: str, origin: str) -> bool:
        return _origin(origin) in self._pools.get(pool_id, ())

    def has_token(self, token: str) -> bool:
        return token in self._tokens.values()

    def auth_header(self, pool_id: str, origin: str) -> str | None:
        if not self.has_origin(pool_id, origin):
            return None
        return f"Bearer {self._tokens[_origin(origin)]}"

    def _current(self, pool_id: str | None) -> dict[str, Any] | None:
        if pool_id is None and len(self._pools) == 1:
            pool_id = next(iter(self._pools))
        report = self._cache.get(pool_id or "")
        if report and not self._stop.is_set() and _fresh(report["pool_v2"], _now_ms()):
            return report
        return None

    def snapshot(self, pool_id: str | None = None) -> dict[str, Any] | None:
        current = self._current(pool_id)
        return copy.deepcopy(current["pool_v2"]) if current else None

    def stats(self, pool_id: str) -> dict[str, Any] | None:
        return copy.deepcopy(self._current(pool_id))
