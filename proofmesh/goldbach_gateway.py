"""Private, outbound Goldbach catalogue and submission gateway (one instance per Host)."""

import argparse
import base64
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from email.utils import parsedate_to_datetime
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError, URLError
from .admission import digest, validate_host_url
from .http_transport import NoRedirect, build_opener, request_json as _http_request_json
from .local_config import atomic_write
from .goldbach import KPROOF_MAGIC, MAX_KPROOF_BYTES
from .goldbach_host import GAP
from .import_gap import public_gap
from .invites import clean_peer_text

UPSTREAM = "https://github.com/CGandGameEngineLearner/goldbach-proofs.git"
SITE = "https://www.movan.tech/goldbach"
API = "/api/admin/goldbach"
CLOSED_LEASE = {"accepted", "expired", "released"}
TERMINAL = CLOSED_LEASE | {"error"}
LEASE_FILES = ("goldbach-lease.json", "goldbach-claim-pending.json")
# Public statements sometimes contain standalone licensing comments. Keep them in
# the merged Lean prelude while leaving the Host's closed-proposition guard intact.
BLOCK_COMMENT = re.compile(r"^[ \t]*/-(?:(?!/-|-/).)*-/[ \t]*(?=\r?$)", re.MULTILINE | re.DOTALL)
DESK_SLUG = re.compile(r"[a-z0-9-]+")
POLL = {"submitting", "submitted", "checking", "kernel_verified"}
CLOSED_STATUSES = ("proved", "resolved", "refutation", "answer_review")
MAX_PUBLIC_RETRY_WAIT = 30
SYNC_RETRY_FILE = "sync-retry-at.json"
PRIORITY_RETRY_FILE = "priority-sync-retry-at.json"
FULL_SYNC_FILE = "full-sync-at.json"
DEFAULT_PRIORITY_SYNC_INTERVAL = 300
DEFAULT_PRIORITY_SYNC_MIN_PRIORITY = 60
DEFAULT_PRIORITY_SYNC_LIMIT = 20


def request_json(args, path, data=None):
    return _http_request_json(args.url, args.token, path, data=data, opener_factory=build_opener)


def _rmtree_readonly(func, target, exc):
    if not os.path.islink(target):
        mode = stat.S_IWRITE | stat.S_IREAD | (stat.S_IEXEC if os.path.isdir(target) else 0)
        os.chmod(target, mode)
    parent = os.path.dirname(target)
    if parent and os.path.isdir(parent):
        os.chmod(parent, os.stat(parent).st_mode | stat.S_IWRITE)
    func(target)


def remove_tree(path):
    try:
        if sys.version_info >= (3, 12):
            shutil.rmtree(path, onexc=_rmtree_readonly)
        else:
            shutil.rmtree(path, onerror=lambda f, p, ei: _rmtree_readonly(f, p, ei[1]))
    except FileNotFoundError:
        return
    except OSError as exc:
        print(f"Warning: failed to remove {path}: {exc}", file=sys.stderr)


class GatewayError(ValueError):
    """Safe diagnostic; never propagate CLI output containing leases or proofs."""


class CatalogueDeferred(GatewayError):
    def __init__(self, retry_at):
        super().__init__(f"official HTTP 429; retry catalogue sync at Unix time {retry_at}")
        self.retry_at = retry_at


class UpstreamUnavailable(GatewayError):
    """Upstream site unreachable or returning 5xx; abort the current batch."""


class DeskBusy(GatewayError):
    """The official desk has no account, fleet or network slot available."""


def command(cwd, args, env=None):
    env = dict(os.environ if env is None else env)
    env.pop("PROOFMESH_TOKEN", None)
    env.update(GIT_TERMINAL_PROMPT="0", GH_PROMPT_DISABLED="1")
    try:
        p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, stdin=subprocess.DEVNULL,
                           text=True, encoding="utf-8", timeout=300, check=False)
    except subprocess.TimeoutExpired:
        raise GatewayError(f"{Path(args[0]).name} timed out") from None
    if p.returncode:
        refused = re.search(r"Desk (claim|submit|status) failed \(([45][0-9]{2})\): ([a-z_]{2,64})\b", p.stderr)
        if refused:
            if refused[1] == "claim" and refused[3] in {"handle_already_active", "fleet_active_limit", "network_active_limit"}:
                raise DeskBusy(f"Goldbach claim deferred ({refused[3]})")
            raise GatewayError(f"Goldbach {refused[1]} HTTP {refused[2]} ({refused[3]})")
        raise GatewayError(f"{Path(args[0]).name} {args[1]} failed (exit {p.returncode})")
    return p.stdout.strip()


def official(repo, args, env=None, *, certificate=None):
    try:
        launcher = ["tools/goldbach.py"]
        if certificate:
            launcher = [str(Path(__file__).with_name("goldbach_kproof_submit.py")), *map(str, certificate)]
        return command(repo, [sys.executable, "-I", *launcher, *args], env)
    except GatewayError as exc:
        if str(exc).startswith("Goldbach "):
            raise
        raise GatewayError(f"official {args[0]} failed") from exc


def account_env(repo, account):
    env = {**os.environ, "GH_HOST": "github.com"}
    who = ["gh", "api", "--hostname", "github.com", "user", "--jq", ".login"]
    # Even an already-active gh profile can change between the identity check and
    # the official CLI's claim. Bind the exact credential for the entire operation.
    injected = env.get("GH_TOKEN") or env.get("GITHUB_TOKEN")
    if injected:
        env["GH_TOKEN"] = injected
        try:
            if command(repo, who, env).casefold() == account.casefold():
                return env
        except GatewayError:
            pass
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env["GH_TOKEN"] = command(repo, ["gh", "auth", "token", "--hostname", "github.com", "--user", account], env)
    if not env["GH_TOKEN"] or command(repo, who, env).casefold() != account.casefold():
        raise GatewayError("configured GitHub account is not authorized on this gateway")
    return env


def save(path, data):
    atomic_write(path, json.dumps(data, ensure_ascii=False))


def read(path, default=None):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return default


def contract(gap):
    statement = gap["statement"]
    comments = BLOCK_COMMENT.findall(statement)
    if comments:
        statement = BLOCK_COMMENT.sub(lambda m: "\n" * m[0].count("\n"), statement)
    payload = public_gap({**gap, "statement": statement})
    # The official template imports Mathlib in addition to the task's imports.
    payload["imports"] = sorted({"Mathlib", *payload["imports"]})
    if comments:
        payload["shared_prelude"] = "\n".join(comments)
    if (not GAP.fullmatch(payload["task_id"]) or len(payload["task_id"]) > 200 or
            gap["file"] != "lean/" + payload["module_name"].replace(".", "/") + ".lean"):
        raise GatewayError("invalid official task id or assigned file")
    return payload


def matches(snapshot, payload):
    # Legacy tasks may have omitted Mathlib. Their frozen imports are immutable.
    return snapshot.get("shared_prelude", "") == payload.get("shared_prelude", "") and all(
        snapshot.get(key) == value or (
            key == "imports" and snapshot.get(key) == [name for name in value if name != "Mathlib"]
        )
        for key, value in payload.items()
    )


def eligible_cut_depth(depth):
    return type(depth) is int and depth >= 2


def public_json(problem, path):
    prefix = "" if problem == "goldbach" else "/problems/" + problem
    opener = build_opener(NoRedirect)
    remaining_wait = MAX_PUBLIC_RETRY_WAIT
    for attempt in range(4):
        try:
            with opener.open(SITE + prefix + path, timeout=30) as stream:
                return json.load(stream)
        except HTTPError as exc:
            exc.close()
            if exc.code >= 500:
                raise UpstreamUnavailable(f"official {path.split('?')[0]} HTTP {exc.code}") from exc
            if exc.code != 429:
                raise GatewayError(f"official {path.split('?')[0]} HTTP {exc.code}") from exc
            retry_after = (exc.headers or {}).get("Retry-After", "")
            now = time.time()
            if retry_after.isascii() and retry_after.isdigit():
                delay = float(retry_after)
            else:
                try:
                    delay = max(0, parsedate_to_datetime(retry_after).timestamp() - now)
                except (TypeError, ValueError, OverflowError, OSError):
                    delay = 2 ** attempt
            if delay > remaining_wait or attempt == 3:
                raise CatalogueDeferred(now + delay) from exc
            remaining_wait -= delay
            time.sleep(delay)
        except (OSError, HTTPException) as exc:
            raise UpstreamUnavailable("official catalogue unavailable") from exc


def _read_active_pages(problem):
    tasks = {}
    expected_total = None
    while True:
        offset = len(tasks)
        page = public_json(problem, f"/api/tasks?limit=100&offset={offset}")
        rows = page.get("tasks") if isinstance(page, dict) else None
        if not isinstance(rows, list):
            raise GatewayError("invalid active task list")
        for row in rows:
            ident = row.get("id") if isinstance(row, dict) else None
            if not isinstance(ident, str) or ident in tasks:
                raise GatewayError("invalid or duplicate active task ID")
            tasks[ident] = row
        available = page.get("available")
        if expected_total is not None and available != expected_total:
            raise GatewayError("inconsistent active task count")
        if available is not None:
            if type(available) is not int or len(tasks) > available:
                raise GatewayError("inconsistent active task count")
            expected_total = available
            if len(tasks) == available:
                return tasks, offset > 0
            if not rows:
                raise GatewayError("incomplete active task list")
        elif len(rows) < 100:
            return tasks, offset > 0


def fetch_active_tasks(problem):
    tasks, paginated = _read_active_pages(problem)
    if paginated:
        # Offset pages can skip a still-active ID even when the total stays constant.
        confirmed, _ = _read_active_pages(problem)
        if tasks.keys() != confirmed.keys():
            raise GatewayError("active task IDs changed during pagination")
        tasks = confirmed
    return list(tasks.values())


def catalogue_gap(problem, item, registered, revision, cache):
    ident = item["id"]
    # A statement revision identifies the frozen contract, not a live claim verdict.
    needs_live_status = ("claims_closed" not in item
                         and not any(item.get(flag) for flag in CLOSED_STATUSES))
    statement_revision = item.get("statement_sha256")
    if not needs_live_status:
        if registered is not None and registered.get("statement"):
            return registered
        cached = read(cache / ident, {})
        if (statement_revision and cached.get("catalogue_revision") == revision
                and cached.get("revision") == statement_revision and cached["gap"].get("id") == ident):
            return cached["gap"]

    gap = public_json(problem, "/api/task?lemma=" + ident)
    if gap["id"] != ident:
        raise GatewayError("catalogue identity mismatch")
    gap["module"] = gap["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
    if registered is not None and registered.get("statement") and contract(registered) != contract(gap):
        raise GatewayError("public detail differs from the published contract")
    save(cache / ident, {"gap": gap, "revision": statement_revision, "catalogue_revision": revision})
    return gap


@dataclass
class CatalogueItem:
    problem: str
    revision: str
    registered: dict | None
    listed: bool
    metadata: dict
    first_seen_at: float | None
    points: int | None
    readiness: str | None


def catalogue_items(args, existing, old, seen, now):
    desks = list(dict.fromkeys(args.problem)) if getattr(args, "problem", None) else ["goldbach"]
    registries = {}
    items = {}
    for problem in desks:
        if not isinstance(problem, str) or not DESK_SLUG.fullmatch(problem):
            raise GatewayError("invalid desk slug")
        manifest = json.loads(official(args.repo, ["catalogue-status", "--problem", problem]))
        rev = manifest["catalogue_revision"]
        if not isinstance(rev, str) or not re.fullmatch(r"[a-f0-9]{40}", rev):
            raise GatewayError("missing published catalogue revision")
        if rev not in registries:
            try:
                command(args.repo, ["git", "cat-file", "-e", rev + "^{commit}"])
            except GatewayError:
                command(args.repo, ["git", "fetch", "--no-tags", UPSTREAM, rev])
            registries[rev] = {
                "goldbach": json.loads(command(args.repo, ["git", "show", rev + ":research/gaps.json"])),
                **json.loads(command(args.repo, ["git", "show", rev + ":research/problems.json"])),
            }
        if problem == "goldbach" and not getattr(args, "problem", None):
            desks.extend(p for p in registries[rev] if p != "goldbach")
        if problem not in registries[rev]:
            raise GatewayError(f"desk missing from published registry: {problem}")
        known = {g["id"]: g for g in registries[rev][problem]["gaps"]}
        published = {g["id"]: g for g in manifest["gaps"]}
        active = {g["id"]: g for g in fetch_active_tasks(problem)}
        previous = {i for i, entry in old.items() if entry.get("problem") == problem}
        for ident in active.keys() | (existing.keys() & (known.keys() | published.keys() | previous)):
            if not GAP.fullmatch(ident) or len(ident) > 200 or ident in items:
                raise GatewayError("invalid or duplicate catalogue ID")
            prior = old.get(ident, {})
            listed = ident in active
            registry_gap = known.get(ident)
            summary = published.get(ident, {})
            row = active.get(ident, {})
            metadata = {**row, **summary, "id": ident}
            if not (registry_gap or {}).get("statement") and metadata.get("statement") and metadata.get("file"):
                module = metadata["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
                registry_gap = {**metadata, "module": metadata.get("module", module)}
            for flag in (*CLOSED_STATUSES, "claims_closed"):
                if row.get(flag):
                    metadata[flag] = True
            generated = "-cut-" in ident or any(source.get("generated") is True
                                                for source in (summary, row, registry_gap or {}))
            if not listed and not summary and registry_gap is None:
                if prior.get("refresh_failed"):
                    # A missing official entry cannot clear a previous conflict.
                    continue
                # Only the last published contract remains available for this removed task.
                registry_gap = prior["gap"]
                generated = prior.get("generated", True) or generated
                metadata["claims_closed"] = False
            metadata["generated"] = generated
            first_seen = prior.get("first_seen_at")
            if first_seen is None:
                first_seen = seen.get(ident)
            if listed:
                first_seen = now if first_seen is None else first_seen
                seen[ident] = first_seen
            items[ident] = CatalogueItem(problem, rev, registry_gap, listed, metadata, first_seen,
                                         row.get("points") if listed else prior.get("points"),
                                         row.get("readiness") if listed else prior.get("readiness"))
    return items


def _is_closed_status(payload):
    return any(payload.get(key) for key in CLOSED_STATUSES) or payload.get("status") in CLOSED_STATUSES


def _active_retry_at(state, *names):
    now = time.time()
    deadlines = []
    for name in names:
        value = read(state / name)
        if value is not None and now < value:
            deadlines.append(value)
    return max(deadlines) if deadlines else None


def resolve_priority_sync_interval(sync_interval, priority_sync_interval):
    if priority_sync_interval is not None:
        return priority_sync_interval
    return 0 if sync_interval == 0 else DEFAULT_PRIORITY_SYNC_INTERVAL


def sync(args):
    """Reconcile published contracts and import the highest-ranked active tasks."""
    retry_path = args.state / SYNC_RETRY_FILE
    retry_at = read(retry_path)
    active_retry = _active_retry_at(args.state, SYNC_RETRY_FILE, PRIORITY_RETRY_FILE)
    if active_retry is not None:
        raise CatalogueDeferred(active_retry)
    request_json(args, API)
    existing = request_json(args, API + "/catalogue")
    path = args.state / "catalogue.json"
    old = read(path, {})
    cache = args.state / "public-details"
    cache.mkdir(exist_ok=True)
    # Keep the discovery time even for tasks deferred by a filter or a failed detail fetch.
    seen_path = cache / "first-seen.json"
    seen = read(seen_path, {})
    now = time.time()
    try:
        items = catalogue_items(args, existing, old, seen, now)
    except CatalogueDeferred as exc:
        save(retry_path, exc.retry_at)
        raise
    save(seen_path, seen)
    catalogue = {i: entry for i, entry in old.items() if i in existing}
    delist = getattr(args, "delist_existing", False)
    max_points = getattr(args, "max_points", None)
    limit = getattr(args, "limit", None)
    non_cut_only = getattr(args, "non_cut_only", False)
    existing_only = getattr(args, "existing_only", False)
    selected = skipped = 0

    def rank(ident):
        item = items[ident]
        return ("gap" in old.get(ident, {}), -(item.first_seen_at or 0),
                item.points if item.points is not None else float("inf"),
                item.metadata["generated"], item.readiness != "ready", ident)

    for ident in sorted(items, key=rank):
        record = items[ident]
        item = record.metadata
        summary = existing.get(ident)
        generated = item["generated"]
        points = record.points
        pick = (record.listed and (limit is None or selected < limit)
                and (max_points is None or points is not None and points <= max_points)
                and not (non_cut_only and generated))
        if summary is None and (not pick or existing_only):
            continue
        try:
            gap = catalogue_gap(record.problem, item, record.registered, record.revision, cache)
            generated = generated or gap.get("generated") is True
            depth = item.get("depth", gap.get("depth"))
            admitted = not generated or eligible_cut_depth(depth)
            claims_closed = item.get("claims_closed", gap.get("claims_closed", False))
            finished = _is_closed_status(item) or _is_closed_status(gap)
            inactive = not admitted or not record.listed or bool(claims_closed or finished)
            pick = pick and not inactive and not (non_cut_only and generated)
            if summary is None and not pick:
                continue
            payload = contract(gap)
            age = now - record.first_seen_at if record.first_seen_at is not None else 0
            fresh = points is not None and points <= 500 or age < 24 * 3600
            if summary is None:
                request_json(args, API + "/catalogue", {**payload, "catalogue_paused": False,
                             "priority": 60 if fresh else 10, "tags": ["fresh"] if fresh else []})
            snapshot = request_json(args, API + "/" + ident)
            if not matches(snapshot, payload):
                raise GatewayError("frozen task differs from the catalogue")
            if summary is not None:
                paused = inactive or (not pick and (delist or summary["catalogue_paused"]))
                tags = summary["tags"]
                policy = {"catalogue_paused": paused}
                if pick and fresh and (summary["catalogue_paused"] or "fresh" not in tags):
                    policy["priority"] = 60
                    if "fresh" not in tags:
                        policy["tags"] = [*tags, "fresh"]
                elif pick and "fresh" in tags and age > 48 * 3600 and (points is None or points > 1000):
                    policy.update(priority=10, tags=[tag for tag in tags if tag != "fresh"])
                if "tags" in policy:
                    policy["expected_tags"] = tags
                if paused != summary["catalogue_paused"] or "priority" in policy:
                    request_json(args, API + "/catalogue/" + ident, policy)
                inactive = paused
            selected += int(pick)
            if admitted and (pick or "gap" in old.get(ident, {}) or inactive):
                fields = ("id", "module", "file", "imports", "statement", "answer_review")
                cached_gap = {key: gap[key] for key in fields if key in gap}
                cached_gap.update(claims_closed=claims_closed, depth=depth)
                catalogue[ident] = dict(problem=record.problem, root=snapshot["root"], inactive=inactive,
                                        catalogue_revision=record.revision, revision=item.get("statement_sha256"),
                                        first_seen_at=record.first_seen_at, points=points, generated=generated,
                                        readiness=record.readiness, gap=cached_gap,
                                        claims_only_pause=bool(claims_closed and not finished),
                                        priority_claims_pause=False,
                                        status_checked_at=now)
            else:
                catalogue.pop(ident, None)
        except CatalogueDeferred as exc:
            # Keep completed Host updates, conflict markers and all unvisited entries.
            save(retry_path, exc.retry_at)
            save(path, catalogue)
            raise
        except HTTPError as exc:
            if exc.code not in (400, 404, 409, 422):
                raise
            diagnostic = f"HTTP {exc.code}"
        except (KeyError, ValueError) as exc:
            diagnostic = str(exc) if isinstance(exc, GatewayError) else type(exc).__name__
        else:
            continue
        print(f"{ident}: import skipped ({diagnostic})", file=sys.stderr)
        skipped += 1
        if summary is not None or ident in old:
            catalogue[ident] = {**old.get(ident, {}), "problem": record.problem, "refresh_failed": True}
            save(path, catalogue)

    if delist:
        # Explicitly covers the whole Host, including tasks outside the requested desks.
        # In-scope contract failures above must never fall through to this bulk operation.
        for ident in existing.keys() - items.keys():
            if not GAP.fullmatch(ident):
                continue
            entry = catalogue.get(ident)
            if entry and entry.get("refresh_failed"):
                print(f"{ident}: skipping delist until its desk verifies the contract", file=sys.stderr)
                skipped += 1
                continue
            if entry and not matches(request_json(args, API + "/" + ident), contract(entry["gap"])):
                print(f"{ident}: frozen task differs from the catalogue", file=sys.stderr)
                skipped += 1
                catalogue[ident] = {**entry, "refresh_failed": True}
                save(path, catalogue)
                continue
            if not existing[ident]["catalogue_paused"]:
                request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": True})
            if entry:
                catalogue[ident] = {**entry, "inactive": True, "claims_only_pause": False,
                                    "priority_claims_pause": False}
    save(path, catalogue)
    save(args.state / FULL_SYNC_FILE, time.time())
    if not skipped:
        if retry_at is not None:
            retry_path.unlink(missing_ok=True)
        (args.state / PRIORITY_RETRY_FILE).unlink(missing_ok=True)
    print(f"Selected {selected} active tasks, skipped {skipped}.")
    return int(bool(skipped))


def _select_priority_candidates(existing, catalogue, *, allowed_problems, min_priority, limit):
    candidates = []
    for ident, summary in existing.items():
        if not GAP.fullmatch(ident):
            continue
        entry = catalogue.get(ident)
        problem = entry.get("problem") if isinstance(entry, dict) else None
        if not entry or entry.get("refresh_failed") or not isinstance(problem, str) or not DESK_SLUG.fullmatch(problem):
            continue
        if allowed_problems is not None and problem not in allowed_problems:
            continue
        if summary.get("status", "ACTIVE") != "ACTIVE":
            continue
        leased_nodes = summary.get("leased_nodes", 0)
        if not leased_nodes and (not summary.get("dispatch_enabled", True) or summary.get("priority", 0) < min_priority):
            continue
        if summary["catalogue_paused"] and not (entry.get("priority_claims_pause") and entry.get("claims_only_pause")):
            continue
        candidates.append(ident)
    candidates.sort(key=lambda ident: (
        existing[ident].get("leased_nodes", 0) == 0,
        catalogue[ident].get("status_checked_at", 0),
        -existing[ident].get("priority", 0),
        ident,
    ))
    return candidates[:limit]


def _check_priority_task(args, ident, summary, entry, now):
    gap = public_json(entry["problem"], "/api/task?lemma=" + ident)
    if not isinstance(gap, dict) or gap.get("id") != ident:
        raise GatewayError("catalogue identity mismatch")
    if (isinstance(entry.get("gap"), dict) and entry["gap"].get("statement")
            and entry["gap"].get("file") and gap.get("statement") and gap.get("file")):
        gap["module"] = gap["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
        if contract(entry["gap"]) != contract(gap):
            raise GatewayError("public detail differs from the cached contract")
    claims_closed = bool(gap.get("claims_closed", False))
    finished = _is_closed_status(gap)
    should_pause = bool(claims_closed or finished)
    paused = resumed = 0
    if should_pause != summary["catalogue_paused"]:
        request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": should_pause})
        if should_pause:
            paused = 1
        else:
            resumed = 1
    updated = {**entry, "inactive": should_pause,
               "claims_only_pause": bool(claims_closed and not finished),
               "priority_claims_pause": bool(should_pause and claims_closed and not finished),
               "status_checked_at": now}
    if isinstance(entry.get("gap"), dict):
        updated["gap"] = {**entry["gap"], "claims_closed": claims_closed}
    return updated, paused, resumed


def sync_priority_statuses(args):
    """Refresh live upstream closed/proved status for high-priority or actively leased tasks."""
    priority_retry_path = args.state / PRIORITY_RETRY_FILE
    active_retry = _active_retry_at(args.state, SYNC_RETRY_FILE, PRIORITY_RETRY_FILE)
    if active_retry is not None:
        raise CatalogueDeferred(active_retry)
    path = args.state / "catalogue.json"
    catalogue = read(path)
    if not catalogue:
        print("Priority-checked 0 tasks, paused 0, resumed 0, skipped 0.")
        return 0
    request_json(args, API)
    # Older Hosts ignore unknown query params and omit status/leased_nodes (handled via defaults).
    existing = request_json(args, API + "/catalogue?include_activity=1")
    selected_ids = _select_priority_candidates(
        existing, catalogue,
        allowed_problems=set(args.problem) if getattr(args, "problem", None) else None,
        min_priority=getattr(args, "priority_sync_min_priority", DEFAULT_PRIORITY_SYNC_MIN_PRIORITY),
        limit=getattr(args, "priority_sync_limit", DEFAULT_PRIORITY_SYNC_LIMIT),
    )
    full_sync_path = args.state / FULL_SYNC_FILE
    if not full_sync_path.exists() and path.exists():
        # Preserve the original full-sync timestamp before rewriting catalogue.json.
        save(full_sync_path, path.stat().st_mtime)
    now = time.time()
    checked = paused = resumed = skipped = 0
    for ident in selected_ids:
        try:
            updated, delta_paused, delta_resumed = _check_priority_task(
                args, ident, existing[ident], catalogue[ident], now
            )
            catalogue[ident] = updated
            paused += delta_paused
            resumed += delta_resumed
            checked += 1
        except CatalogueDeferred as exc:
            save(priority_retry_path, exc.retry_at)
            save(path, catalogue)
            raise
        except UpstreamUnavailable:
            save(path, catalogue)
            raise
        except HTTPError as exc:
            code = exc.code
            exc.close()
            if code not in (400, 404, 409, 422):
                raise
            print(f"{ident}: priority status check skipped (HTTP {code})", file=sys.stderr)
            skipped += 1
        except (KeyError, ValueError) as exc:
            diagnostic = str(exc) if isinstance(exc, GatewayError) else type(exc).__name__
            print(f"{ident}: priority status check skipped ({diagnostic})", file=sys.stderr)
            skipped += 1
    save(path, catalogue)
    if not skipped and read(priority_retry_path) is not None:
        priority_retry_path.unlink(missing_ok=True)
    print(f"Priority-checked {checked} tasks, paused {paused}, resumed {resumed}, skipped {skipped}.")
    return int(bool(skipped))


class Gateway:
    def __init__(self, args):
        self.args = args
        catalogue = read(args.state / "catalogue.json")
        if catalogue is None:
            raise GatewayError("run goldbach-gateway sync first")
        # Legacy catalogues predate the depth check. Existing submission receipts
        # can still be polled until sync confirms which tasks may acquire leases.
        self.catalogue = {key: entry for key, entry in catalogue.items()
                          if not entry.get("refresh_failed") and (
                              entry.get("generated") is False and "-cut-" not in key
                              or eligible_cut_depth(entry.get("gap", {}).get("depth")))}
        self.jobs = read(args.state / "jobs.json", {})
        for job in self.jobs.values():
            # Older journals overwrote the receipt version when skipping identical source.
            if job.get("diagnostic") == "证明与主站已拒绝的提交相同" and job["state"] == "rejected":
                job.update(skipped_version=job["version"], version=0,
                           diagnostic=f"合并版本 {job['version']} 源码相同，已跳过。原回执版本未记录")
            pending = job["resume_state"] if job["state"] == "blocked" else job["state"]
            if pending == "submitting" and job.get("previous_id") == job["submission_id"]:
                job["submission_id"] = ""

    def record(self, ident, **fields):
        updated = {**self.jobs.get(ident, {}), **fields, "updated": time.time()}
        save(self.args.state / "jobs.json", {**self.jobs, ident: updated})
        self.jobs.setdefault(ident, {}).update(updated)
        if fields.get("state") in CLOSED_LEASE:
            self.clean_checkout(self.checkout_path(ident))
        elif fields.get("state") == "blocked" and fields.get("resume_state") == "claiming":
            self.clean_checkout(self.checkout_path(ident), preserve_lease=True)

    def policy(self, ident=None, *, submit_format=None):
        path = API if ident is None else API + "/" + ident
        if submit_format is not None:
            path += "?submit_format=" + submit_format
        return request_json(self.args, path)

    def checkout_path(self, ident, attempt=None):
        if attempt is None:
            attempt = self.jobs.get(ident, {}).get("attempt", 0)
        return self.args.state / (f"{ident}.{attempt}" if attempt else ident)

    def clean_checkout(self, path, *, preserve_lease=False):
        if path.parent != self.args.state or path.is_symlink() or not path.is_dir():
            return
        resolved = path.resolve()
        if resolved.parent != self.args.state.resolve():
            return
        source = getattr(self.args, "repo", None)
        if source is not None and source.resolve().is_relative_to(resolved):
            return
        if preserve_lease and any((path / ".git" / name).exists() for name in LEASE_FILES):
            return
        remove_tree(path)

    def checkout(self, path):
        if not path.exists():
            with tempfile.TemporaryDirectory(dir=self.args.state) as temp:
                clone = Path(temp) / "checkout"
                command(self.args.state, ["git", "clone", "--reference-if-able", str(self.args.repo), "--no-checkout",
                                          "--branch", "main", "--depth", "1", "--single-branch", UPSTREAM, str(clone)])
                command(clone, ["git", "sparse-checkout", "set", "--no-cone", "/tools/"])
                command(clone, ["git", "checkout", "main"])
                clone.rename(path)
        return path

    @staticmethod
    def eligible(task, entry, account, *, registered=False):
        resume = registered and entry.get("claims_only_pause") and task.get("dispatch_enabled", True)
        return (task["backend"] == "lean" and task["mode"] != "disabled"
                and (resume or not (entry["inactive"] or task.get("catalogue_paused"))) and task["account"].lower() == account.lower()
                and task["root"] == entry["root"]
                and matches(task, contract(entry["gap"]))
                and bool(task["source"] or (task["mode"] == "on_progress" and task["progress"])))

    def reconcile(self, ident, job, repo, env):
        """Return the official state when an interrupted upload needs reconciliation."""
        status = json.loads(official(repo, ["status", "--json"], env))
        if (status.get("gap") != ident or status.get("kind") != "prove"
                or status.get("handle", "").lower() != job["account"].lower()):
            raise GatewayError("status identity mismatch")
        remote = status["state"]
        if job["state"] == "claimed":
            if remote == "working":
                self.record(ident, lease_checked_at=time.time())
                return remote
            if remote not in {"expired", "released"}:
                raise GatewayError("official lease has changed outside the gateway")
        if job["state"] in POLL - {"submitting"} and job["submission_id"] != status.get("submission_id"):
            raise GatewayError("status receipt differs from the registered submission")
        lease = read(repo / ".git/goldbach-lease.json", {})
        if job["state"] == "submitting":
            receipt = lease.get("requested", {})
            uploaded = (receipt.get("uploaded") and receipt.get("head") == job["head"]
                        and receipt.get("submission_id") == status.get("submission_id"))
            previous_rejection = (remote == "rejected" and job["previous_id"]
                                  and status.get("submission_id") == job["previous_id"])
            if remote == "working" or previous_rejection:
                # A local receipt may be newer than this status. A new remote ID also confirms registration.
                remote_id = status.get("submission_id")
                local_registration = receipt.get("head") == job["head"] and receipt.get("submission_id") != job["previous_id"]
                if (remote_id and remote_id != job["previous_id"]) or local_registration:
                    return False
                return remote
            if remote == "submitted" and not uploaded:
                if not status.get("submission_id") or status["submission_id"] == job["previous_id"]:
                    raise GatewayError("status has no new registered submission")
                return remote
        if remote not in TERMINAL | {"rejected", "submitted", "checking", "kernel_verified"}:
            raise GatewayError("unexpected official submission state")
        diagnostic = clean_peer_text(str(status.get("diagnostic") or status.get("release_reason") or ""))
        for secret in (lease.get("token"), self.args.token, env.get("GH_TOKEN"), env.get("GITHUB_TOKEN")):
            if secret:
                diagnostic = diagnostic.replace(secret, "[redacted]")
        self.record(ident, state=remote, diagnostic=diagnostic[:512], submission_id=status.get("submission_id") or job["submission_id"],
                    published_sha=status.get("published_sha") or "")
        return False

    def ensure_lease(self, ident, job, entry, repo, env):
        lease_file = repo / ".git/goldbach-lease.json"
        lease = read(lease_file)
        if not lease:
            if job["state"] != "claiming":
                raise GatewayError("bound checkout has no official lease")
            if not self.eligible(self.policy(ident), entry, job["account"]):
                return False
            if (repo / ".git/info/sparse-checkout").is_file():
                # Anchor the gitignore-style pattern to this exact proof path.
                target = re.sub(r"([*?\[\\ ])", r"\\\1", entry["gap"]["file"])
                command(repo, ["git", "sparse-checkout", "add", "--", "/" + target])
            official(repo, ["claim", ident, "--problem", entry["problem"]], env)
            lease = read(lease_file)
        if (not lease or lease["handle"].lower() != job["account"].lower() or lease.get("kind", "prove") != "prove"
                or lease.get("problem", "goldbach") != entry["problem"] or contract(lease["gap"]) != contract(entry["gap"])
                or command(repo, ["git", "branch", "--show-current"]) != lease["branch"]):
            raise GatewayError("official lease differs from the frozen task or account")
        if job["state"] == "claiming":
            self.record(ident, state="claimed", lease_checked_at=time.time())
        return True

    def submit(self, ident, job, task, entry, repo, env, *, registered=False):
        account = job["account"]
        submit_format = task.get("submit_format", "source")
        target = entry["gap"]["file"]
        path = repo / target
        if path.resolve() != path or not path.is_relative_to(repo):
            raise GatewayError("invalid proof destination")
        rejected_format = job.get("submit_format", "source")
        if job["state"] == "submitting":
            if (task["merge_version"] != job["version"] or command(repo, ["git", "rev-parse", "HEAD"]) != job["head"]
                    or path.read_bytes() != task["source"].encode()):
                raise GatewayError("pending submission version changed")
            model, harness = job["model"], job["harness"]
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(task["source"].encode())
            command(repo, ["git", "add", "--", target])
            commit = ["git", "-c", "user.name=" + account, "-c",
                      "user.email=" + account + "@users.noreply.github.com", "commit"]
            if command(repo, ["git", "diff", "--cached", "--name-only"]):
                command(repo, [*commit, "-m", "Prove " + ident, "--", target])
            credits = request_json(self.args, "/api/tasks/" + ident + "/credits")
            model, harness = credits["primary_model"], credits["primary_harness"]
            choices = re.search(r"--harness \{([^}]+)\}", official(repo, ["submit", "--help"], env))
            if choices and harness not in choices[1].split(","):
                harness = "other"
        head = command(repo, ["git", "rev-parse", "HEAD"])
        proof = None
        kproof_sha256 = None
        if submit_format == "kproof":
            bundle = request_json(self.args, "/api/tasks/" + ident + "/certificate?download=1")
            if (bundle["status"] != "READY" or bundle["merge_version"] != task["merge_version"]
                    or bundle["lean"] != task["source"] or bundle["module"] != task["module_name"]
                    or bundle["statement"] != task["frozen_statement"]):
                return
            proof = base64.b64decode(bundle["kproof"], validate=True)
            if (not len(KPROOF_MAGIC) < len(proof) <= MAX_KPROOF_BYTES or not proof.startswith(KPROOF_MAGIC)
                    or digest(proof) != bundle["kproof_sha256"]
                    or digest(task["source"].encode()) != bundle["source_sha256"]):
                raise GatewayError("KProof 与当前提交的源码或摘要不匹配")
            kproof_sha256 = bundle["kproof_sha256"]
            if registered and job.get("kproof_sha256") and job["kproof_sha256"] != kproof_sha256:
                return
        # Re-read authorization and the verified version after checkout and certificate preparation.
        same_attempt = job["state"] == "submitting" and submit_format == job.get("submit_format", "source")
        current = self.policy(ident, submit_format=submit_format) if registered else self.policy(ident)
        if (not self.eligible(current, entry, account, registered=registered) or current["merge_version"] != task["merge_version"]
                or current["source"] != task["source"] or current.get("submit_format", "source") != submit_format):
            return
        if job["state"] == "rejected":
            if (rejected_format == submit_format and job.get("kproof_sha256") == kproof_sha256 and (
                    current["merge_version"] == job["version"] or job["head"]
                    and not command(repo, ["git", "diff", "--name-only", job["head"], head, "--", target]))):
                contents = "源码和证书" if kproof_sha256 else "源码"
                self.record(ident, state="rejected", head=job["head"], submission_id=job["submission_id"],
                            version=job["version"], skipped_version=current["merge_version"],
                            submit_format=rejected_format, kproof_sha256=kproof_sha256,
                            diagnostic=f"合并版本 {current['merge_version']} 与主站已拒绝的{contents}相同，已跳过")
                return
            if head == job["head"]:
                # The official CLI returns the old receipt when the commit has not changed.
                command(repo, [*commit, "--allow-empty", "-m", f"Submit {ident} as {submit_format}"])
                head = command(repo, ["git", "rev-parse", "HEAD"])
        failures = job.get("failures", 0) if same_attempt else 0
        # Keep the last receipt for reconciliation until the desk issues one for this attempt.
        previous_id = job["submission_id"] or job.get("previous_id", "")
        previous_version = job["version"] if job["submission_id"] else job.get("previous_version", 0)
        previous_format = rejected_format if job["submission_id"] else job.get("previous_format", "source")
        previous_kproof_sha256 = job.get("kproof_sha256") if job["submission_id"] else job.get("previous_kproof_sha256")
        self.record(ident, state="submitting", head=head, model=model, harness=harness, failures=failures,
                    previous_id=previous_id, previous_version=previous_version, previous_format=previous_format,
                    previous_kproof_sha256=previous_kproof_sha256, submission_id="", kproof_sha256=kproof_sha256,
                    version=current["merge_version"], skipped_version=0, diagnostic="", submit_format=submit_format)
        args = ["submit", "--model", model, "--harness", harness]
        if proof is None:
            official(repo, [*args, "--no-kproof"], env)
        else:
            with tempfile.TemporaryDirectory(prefix="kproof-", dir=self.args.state) as staging:
                artifact = Path(staging) / "proof.kproof"
                artifact.write_bytes(proof)
                official(repo, args, env, certificate=(artifact, bundle["source_sha256"], bundle["kproof_sha256"]))
        receipt = read(repo / ".git/goldbach-lease.json")["requested"]
        if not receipt.get("uploaded") or receipt.get("head") != head:
            raise GatewayError("official CLI did not confirm the upload")
        self.record(ident, state="submitted", failures=0, submission_id=receipt["submission_id"])

    def step(self, ident):
        job = self.jobs.get(ident, {})
        state = job.get("state")
        if state in TERMINAL - {"expired"} or state == "blocked":
            return
        poll = state in POLL or (state == "claimed" and time.time() - job.get("lease_checked_at", 0) >= 300)
        if poll:
            repo = self.checkout_path(ident)
            try:
                env = account_env(self.args.repo, job["account"])
                remote = self.reconcile(ident, job, repo, env)
            except (OSError, ValueError, KeyError) as exc:
                # A status check cannot upload anything. Leave its journal available for the next poll.
                diagnostic = str(exc) if isinstance(exc, GatewayError) else type(exc).__name__
                print(f"{ident}: status check failed: {diagnostic}", file=sys.stderr)
                return
            if not remote:
                return
        entry = self.catalogue.get(ident)
        registered = state == "submitting" and remote == "submitted"
        if not entry or job.get("root", entry["root"]) != entry["root"]:
            return
        if entry["inactive"] and not (registered and entry.get("claims_only_pause")):
            return
        task = self.policy(ident)
        pending_format = job.get("submit_format", "source")
        if registered:
            # Resume a registered upload with its original version and format.
            task = self.policy(ident, submit_format=pending_format)
            if task["merge_version"] != job["version"] or task.get("submit_format", "source") != pending_format:
                return
        account = task["account"]
        if not account or not self.eligible(task, entry, account, registered=registered):
            return
        if state not in {None, "expired"} and job["account"].lower() != account.lower():
            git_dir = self.checkout_path(ident) / ".git"
            if state != "claiming" or any((git_dir / name).exists() for name in LEASE_FILES):
                return
            self.record(ident, account=account, retry_after=0)
        if state in {"claimed", "rejected", "submitting"} and not task["source"]:
            return
        if state == "rejected" and task.get("submit_format", "source") == pending_format:
            # Older KProof journals could skip a revision without comparing certificates.
            skipped_version = job.get("skipped_version", 0)
            if pending_format == "kproof" and not job.get("kproof_sha256"):
                skipped_version = 0
            if task["merge_version"] <= max(job["version"], skipped_version):
                return
        if state == "submitting" and not registered and (
                task["merge_version"] > job["version"] or
                remote == "rejected" and task.get("submit_format", "source") != pending_format):
            # Keep the journal intact until submit has revalidated and prepared the replacement.
            if remote == "rejected":
                receipt = read(repo / ".git/goldbach-lease.json", {}).get("requested", {})
                rejected_head = receipt.get("head") if receipt.get("submission_id") == job["previous_id"] else None
                job = {**job, "state": "rejected", "head": rejected_head,
                       "submission_id": job["previous_id"], "version": job.get("previous_version", 0),
                       "submit_format": job.get("previous_format", "source"),
                       "kproof_sha256": job.get("previous_kproof_sha256")}
            else:
                job = {**job, "state": "claimed"}
        if not job or state == "expired":
            # Journal the new checkout before claiming. A restart must never reuse an expired lease.
            attempt = job.get("attempt", 0) + 1 if state == "expired" else 0
            if state == "expired":
                self.clean_checkout(self.checkout_path(ident))
            self.jobs[ident] = {}
            self.record(ident, state="claiming", attempt=attempt, account=account, root=entry["root"],
                        version=0, submission_id="", published_sha="")
            job = self.jobs[ident]
        if not poll:
            env = account_env(self.args.repo, account)
            repo = self.checkout(self.checkout_path(ident))
        if self.ensure_lease(ident, job, entry, repo, env) and task["source"]:
            self.submit(ident, job, task, entry, repo, env, registered=registered)

    def cycle(self):
        for ident, job in self.jobs.items():
            # Advancing the attempt is only possible after the previous lease expires.
            attempt = job.get("attempt", 0)
            for expired_attempt in range(attempt):
                self.clean_checkout(self.checkout_path(ident, expired_attempt))
            if job["state"] in CLOSED_LEASE:
                self.clean_checkout(self.checkout_path(ident))
        plan = self.policy()
        existing = [i for i, j in self.jobs.items() if j["state"] not in TERMINAL | {"blocked"}]
        fresh = []
        if plan["account"] and plan["mode"] != "disabled":
            fresh = [i for i in plan["candidates"] if self.jobs.get(i, {}).get("state") in {None, "expired"}
                     and i in self.catalogue and not self.catalogue[i]["inactive"]]
        cooldown = max((j.get("retry_after", 0) for j in self.jobs.values()
                        if j["account"].lower() == plan["account"].lower()), default=0)
        for ident in [*existing, *fresh]:
            state = self.jobs.get(ident, {}).get("state")
            if state == "claiming" and (self.checkout_path(ident) / ".git/goldbach-lease.json").is_file():
                # The official CLI saved the lease before we journaled it. Poll with its owner
                # before applying the configured account, claim cooldown, or catalogue policy.
                self.record(ident, state="claimed", lease_checked_at=0, retry_after=0)
                state = "claimed"
            if state in {None, "claiming", "expired"} and time.time() < cooldown:
                continue
            # Only the desk knows which leases are currently active. DeskBusy
            # defers further claims while existing submissions keep getting polled.
            try:
                self.step(ident)
            except DeskBusy:
                cooldown = time.time() + 300
                self.record(ident, retry_after=cooldown)
                if self.jobs[ident]["state"] == "claiming":
                    self.clean_checkout(self.checkout_path(ident), preserve_lease=True)
            except (URLError, TimeoutError):
                if self.jobs.get(ident, {}).get("state") == "claiming":
                    self.clean_checkout(self.checkout_path(ident), preserve_lease=True)
                print(f"{ident}: Host or network unavailable", file=sys.stderr)
            except (OSError, ValueError, KeyError) as exc:
                diagnostic = str(exc) if isinstance(exc, GatewayError) else type(exc).__name__
                job = self.jobs.get(ident)
                if job:
                    if job["state"] == "submitting":
                        failures = job.get("failures", 0) + 1
                        self.record(ident, failures=failures)
                        if failures >= 3:
                            self.record(ident, state="blocked", resume_state="submitting", diagnostic=diagnostic)
                    elif job["state"] not in POLL:
                        self.record(ident, state="blocked", resume_state=job["state"], diagnostic=diagnostic)
                print(f"{ident}: {diagnostic}", file=sys.stderr)
        fields = ("account", "state", "version", "submission_id", "published_sha")
        recent = sorted(self.jobs, key=lambda i: self.jobs[i]["updated"], reverse=True)[:100]
        request_json(self.args, API + "/report",
                     {"jobs": [dict(task=i, diagnostic=self.jobs[i].get("diagnostic", ""), **{k: self.jobs[i][k] for k in fields}) for i in recent]})


def delist_all(args):
    request_json(args, API)
    paused = 0
    for ident, entry in request_json(args, API + "/catalogue").items():
        if GAP.fullmatch(ident) and not entry["catalogue_paused"]:
            request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": True})
            paused += 1
    state = getattr(args, "state", None)
    if state is not None:
        path = state / "catalogue.json"
        catalogue = read(path)
        if isinstance(catalogue, dict) and catalogue:
            updated = False
            for ident, entry in list(catalogue.items()):
                if GAP.fullmatch(ident) and isinstance(entry, dict) and (
                        not entry.get("inactive") or entry.get("claims_only_pause")
                        or entry.get("priority_claims_pause")):
                    catalogue[ident] = {**entry, "inactive": True,
                                        "claims_only_pause": False,
                                        "priority_claims_pause": False}
                    updated = True
            if updated:
                full_sync_path = state / FULL_SYNC_FILE
                if not full_sync_path.exists() and path.exists():
                    save(full_sync_path, path.stat().st_mtime)
                save(path, catalogue)
    print(f"Paused {paused} Goldbach tasks.")
    return 0


def main(argv=None):
    import fcntl  # The gateway runs on a dedicated POSIX machine.
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("sync", "sync-priority", "run", "once", "retry", "delist-all"))
    parser.add_argument("--state", type=Path, required=True, help="private gateway directory outside all checkouts")
    parser.add_argument("--repo", type=Path, required=True, help="trusted official Goldbach main checkout")
    parser.add_argument("--url", required=True, help="ProofMesh Host URL")
    parser.add_argument("--task", help="blocked gap to retry")
    parser.add_argument("--interval", type=int, default=60)
    parser.add_argument("--sync-interval", type=int, default=86400,
                        help="seconds between catalogue updates in run mode, 0 for explicit sync only")
    parser.add_argument("--priority-sync-interval", type=int, default=None,
                        help="seconds between lightweight upstream status checks for high-priority or actively leased tasks in run mode (default: 300, or 0 when --sync-interval is 0)")
    parser.add_argument("--priority-sync-min-priority", type=int, default=DEFAULT_PRIORITY_SYNC_MIN_PRIORITY,
                        help="minimum Host task priority eligible for lightweight status checks (default: 60)")
    parser.add_argument("--priority-sync-limit", type=int, default=DEFAULT_PRIORITY_SYNC_LIMIT,
                        help="maximum tasks checked per lightweight priority status cycle (default: 20)")
    parser.add_argument("--existing-only", action="store_true",
                        help="refresh catalogue entries for tasks already on the Host without importing new tasks")
    parser.add_argument("--problem", action="append", help="desk to sync (repeatable, default: all desks)")
    parser.add_argument("--max-points", type=int, help="select only active tasks up to this point value")
    parser.add_argument("--non-cut-only", action="store_true", help="select only non-generated tasks")
    parser.add_argument("--limit", type=int, help="maximum active tasks selected across all desks")
    parser.add_argument("--delist-existing", action="store_true", help="pause every unselected Goldbach task on the Host")
    args = parser.parse_args(argv)
    if args.limit is not None and args.limit < 0:
        parser.error("--limit must be non-negative")
    if args.priority_sync_interval is not None and args.priority_sync_interval < 0:
        parser.error("--priority-sync-interval must be non-negative")
    if not 1 <= args.priority_sync_min_priority <= 100:
        parser.error("--priority-sync-min-priority must be between 1 and 100")
    if args.priority_sync_limit < 1:
        parser.error("--priority-sync-limit must be positive")
    args.token = os.environ.get("PROOFMESH_TOKEN")
    validate_host_url(args.url, secure_for="Goldbach gateway")
    if not args.token or args.interval < 1 or args.sync_interval < 0:
        parser.error("set PROOFMESH_TOKEN to a Host administrator credential and use a positive interval")
    args.state, args.repo = args.state.resolve(), args.repo.resolve()
    if args.state.is_relative_to(args.repo) or args.repo.is_relative_to(args.state):
        parser.error("use separate directories for the public checkout and private gateway state")
    args.state.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.state.stat().st_mode & 0o077:
        parser.error("the gateway state directory must be private (0700)")
    with (args.state / "gateway.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        host_file = args.state / "host.json"
        if read(host_file, args.url.rstrip("/")) != args.url.rstrip("/"):
            parser.error("gateway state belongs to another Host")
        save(host_file, args.url.rstrip("/"))
        if args.action == "delist-all":
            return delist_all(args)
        if args.action == "sync":
            return sync(args)
        if args.action == "sync-priority":
            return sync_priority_statuses(args)
        if args.action == "retry":
            gateway = Gateway(args)
            job = gateway.jobs.get(args.task)
            if not job or job["state"] != "blocked":
                parser.error("--task must identify a blocked gateway job")
            gateway.record(args.task, state=job["resume_state"], failures=0, diagnostic="")
            return 0
        retry_sync_at = 0
        retry_partial = False
        priority_sync_interval = resolve_priority_sync_interval(args.sync_interval, args.priority_sync_interval)
        next_priority_sync_at = 0
        catalog = args.state / "catalogue.json"
        full_sync_path = args.state / FULL_SYNC_FILE
        retry_path = args.state / SYNC_RETRY_FILE
        priority_retry_path = args.state / PRIORITY_RETRY_FILE
        while True:
            try:
                now = time.time()
                pending = read(retry_path) if args.action == "run" else None
                priority_pending = read(priority_retry_path) if args.action == "run" else None
                backoff_until = max(pending or 0, priority_pending or 0)
                last_full_sync = read(full_sync_path)
                if last_full_sync is None and catalog.exists():
                    last_full_sync = catalog.stat().st_mtime
                ran_full_sync = False
                if args.action == "run" and now >= max(retry_sync_at, backoff_until) and (
                        pending is not None or retry_partial or not catalog.exists() or
                        (args.sync_interval and last_full_sync is not None and now - last_full_sync >= args.sync_interval)):
                    retry_sync_at = now + 300
                    ran_full_sync = True
                    try:
                        retry_partial = bool(sync(args))
                        if priority_sync_interval:
                            next_priority_sync_at = time.time() + priority_sync_interval
                    except CatalogueDeferred as exc:
                        retry_sync_at = 0  # The persisted deadline governs the next attempt.
                        retry_partial = False
                        print(exc, file=sys.stderr)
                    except (URLError, TimeoutError, GatewayError):
                        if priority_sync_interval:
                            next_priority_sync_at = max(next_priority_sync_at, retry_sync_at)
                        print("Catalogue refresh failed; retry in five minutes.", file=sys.stderr)
                if (args.action == "run" and not ran_full_sync and priority_sync_interval
                        and catalog.exists() and now >= max(next_priority_sync_at, backoff_until)):
                    next_priority_sync_at = now + priority_sync_interval
                    try:
                        sync_priority_statuses(args)
                    except CatalogueDeferred as exc:
                        next_priority_sync_at = exc.retry_at
                        print(exc, file=sys.stderr)
                    except (URLError, TimeoutError, GatewayError):
                        print("Priority catalogue status check failed; retry on next cycle.", file=sys.stderr)
                if catalog.exists() or args.action == "once":
                    Gateway(args).cycle()
            except (URLError, TimeoutError):
                if args.action == "once":
                    raise
                print("ProofMesh Host unavailable", file=sys.stderr)
            if args.action == "once":
                return 0
            fcntl.flock(lock, fcntl.LOCK_UN)
            time.sleep(args.interval)
            fcntl.flock(lock, fcntl.LOCK_EX)
