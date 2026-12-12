"""Private, outbound Goldbach catalogue and submission gateway (one instance per Host)."""

from __future__ import annotations

import argparse
import base64
import copy
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import closing, contextmanager
from dataclasses import dataclass
from email.utils import parsedate_to_datetime
from http.client import HTTPException
from pathlib import Path
from urllib.error import HTTPError, URLError

from . import goldbach_policy
from .admission import digest, validate_host_url
from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled
from .db import ProofMeshDB
from .goldbach import KPROOF_MAGIC, MAX_KPROOF_BYTES
from .goldbach_host import (
    DEFAULT_BASE_BACKOFF_SECONDS,
    DEFAULT_JITTER_RATIO,
    DEFAULT_MAX_BACKOFF_SECONDS,
    GATEWAY_SYNC_STATE_SETTING_NAME,
    GAP,
    GoldbachOutboxStore,
    GoldbachSyncStateStore,
    OutboxReconciler,
    OutboxState,
    RemoteProbeResult,
    list_priority_sync_tasks,
    make_idempotency_key,
    validate_gateway_transition,
)
from .goldbach_runtime import atomic_write, clean_peer_text, request_json
from .goldbach_sources import submission_sources
from .http_transport import build_opener
from .import_gap import NoRedirect, public_gap
from .local_config import StaleSetting

UPSTREAM = "https://github.com/CGandGameEngineLearner/goldbach-proofs.git"
SITE = os.environ.get("GOLDBACH_SITE", "https://www.goldbach.tech").rstrip("/")
API = "/api/admin/goldbach"
CLOSED_LEASE = {"accepted", "expired", "released"}
TERMINAL = CLOSED_LEASE | {"error"}
LEASE_FILES = ("goldbach-lease.json", "goldbach-claim-pending.json")
# Public statements sometimes contain standalone licensing comments. Keep them in
# the merged Lean prelude while leaving the Host's closed-proposition guard intact.
BLOCK_COMMENT = re.compile(r"^[ \t]*/-(?:(?!/-|-/).)*-/[ \t]*(?=\r?$)", re.MULTILINE | re.DOTALL)
POLL = {"submitting", "submitted", "checking", "kernel_verified"}
CLOSED_STATUSES = ("proved", "resolved", "refutation", "answer_review")
SOLVED_STATUSES = ("proved", "resolved", "refutation")
MAX_PUBLIC_RETRY_WAIT = 30
SYNC_RETRY_FILE = "sync-retry-at.json"
GATEWAY_JOBS_SETTING = "goldbach_gateway_jobs"
GATEWAY_CATALOGUE_SETTING = "goldbach_gateway_catalogue"
# Every action below reads or writes gateway state. They refuse to start without a
# database connection instead of silently degrading to the legacy sidecar directory.
DB_REQUIRED_ACTIONS = frozenset({"sync", "sync-priority", "run", "once", "retry"})
DATABASE_REQUIRED_HINT = (
    "gateway state requires PostgreSQL: set PROOFMESH_DATABASE_URL or pass --database-url/--db. "
    "The file backend is offline-test only; pass --allow-file-state to opt in."
)
FILE_STATE_HELP = (
    "offline tests only: outbox/sync_state stay in process memory, so a crash loses the "
    "idempotency ledger (仅用于离线测试，outbox/sync_state 是进程内存，进程崩溃会丢幂等账本)"
)
# The certificate adapter runs as a module rather than as a file path, so an
# installed wheel works too. ``-I`` drops the working directory from sys.path,
# hence the explicit package root hop inside the bootstrap snippet.
PACKAGE_ROOT = Path(__file__).resolve().parent.parent
KPROOF_LAUNCHER = (
    "import runpy, sys; sys.path.insert(0, sys.argv.pop(1)); "
    "runpy.run_module('proofmesh.goldbach_kproof_submit', run_name='__main__')"
)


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


class DeskBusy(GatewayError):
    """The official desk has no account, fleet or network slot available."""


class _MemoryRuntimeSettingsCursor:
    def __init__(self, rows=None, rowcount=0):
        self._rows = list(rows or [])
        self.rowcount = rowcount

    def fetchone(self):
        return self._rows[0] if self._rows else None

    def fetchall(self):
        return list(self._rows)


class _MemoryRuntimeSettingsConn:
    """In-memory runtime_settings CAS adapter for legacy file-only Gateway tests (zero extra disk files)."""

    def __init__(self, store: dict[str, tuple[str, int]]):
        self._store = store

    def execute(self, sql: str, params=None):
        normalized = " ".join(sql.split()).lower()
        params = tuple(params or ())
        if normalized.startswith("select value,version from runtime_settings where name="):
            row = self._store.get(params[0])
            return _MemoryRuntimeSettingsCursor([row] if row is not None else [], 1 if row else 0)
        if normalized.startswith("update runtime_settings set value="):
            value, name, expected_version = params
            current = self._store.get(name)
            if current is None or current[1] != expected_version:
                return _MemoryRuntimeSettingsCursor([], 0)
            self._store[name] = (value, expected_version + 1)
            return _MemoryRuntimeSettingsCursor([], 1)
        if normalized.startswith("insert into runtime_settings"):
            name, value = params
            if name in self._store:
                return _MemoryRuntimeSettingsCursor([], 0)
            self._store[name] = (value, 1)
            return _MemoryRuntimeSettingsCursor([], 1)
        raise ValueError(f"unsupported memory runtime_settings SQL: {sql}")


class _MemoryRuntimeSettingsDB:
    def __init__(self):
        self._lock = threading.RLock()
        self._store: dict[str, tuple[str, int]] = {}

    @contextmanager
    def transaction(self, write: bool = True):
        with self._lock:
            snapshot = copy.deepcopy(self._store) if write else self._store
            try:
                yield _MemoryRuntimeSettingsConn(self._store)
            except BaseException:
                if write:
                    self._store = snapshot
                raise


class PgGatewayStateBackend:
    """PG ``runtime_settings`` CAS-backed gateway storage with zero local JSON sidecars."""

    is_pg = True

    def __init__(self, db, *, max_cas_retries: int = 8):
        self.db = db
        self.max_cas_retries = max(1, int(max_cas_retries))
        self.outbox = GoldbachOutboxStore(db, max_cas_retries=self.max_cas_retries)
        self.sync_state = GoldbachSyncStateStore(
            db, setting_name=GATEWAY_SYNC_STATE_SETTING_NAME, max_cas_retries=self.max_cas_retries,
        )

    def _read_setting(self, name: str, default):
        with self.db.transaction(write=False) as conn:
            value, _ = goldbach_policy.read_setting(conn, name, default)
        return copy.deepcopy(value)

    def _mutate_setting(self, name: str, default, updater):
        for attempt in range(self.max_cas_retries):
            try:
                with self.db.transaction(write=True) as conn:
                    current, version = goldbach_policy.read_setting(conn, name, copy.deepcopy(default))
                    updated = updater(copy.deepcopy(current))
                    goldbach_policy.save_setting(conn, name, version, updated)
                    return copy.deepcopy(updated)
            except StaleSetting:
                if attempt + 1 >= self.max_cas_retries:
                    raise
        raise StaleSetting(f"CAS retry limit exceeded for {name}")

    def read_catalogue_doc(self) -> dict:
        doc = self._read_setting(GATEWAY_CATALOGUE_SETTING, None)
        if not isinstance(doc, dict):
            return {"catalogue": None, "first_seen": {}, "public_details": {}}
        return {
            "catalogue": doc.get("catalogue"),
            "first_seen": dict(doc.get("first_seen") or {}),
            "public_details": dict(doc.get("public_details") or {}),
        }

    def read_catalogue(self, default=None):
        cat = self.read_catalogue_doc()["catalogue"]
        return default if cat is None else cat

    def save_catalogue(self, catalogue: dict) -> None:
        self._mutate_setting(
            GATEWAY_CATALOGUE_SETTING,
            {"catalogue": {}, "first_seen": {}, "public_details": {}},
            lambda doc: {**doc, "catalogue": copy.deepcopy(catalogue)},
        )

    def read_first_seen(self) -> dict:
        return self.read_catalogue_doc()["first_seen"]

    def save_first_seen(self, seen: dict) -> None:
        self._mutate_setting(
            GATEWAY_CATALOGUE_SETTING,
            {"catalogue": None, "first_seen": {}, "public_details": {}},
            lambda doc: {**doc, "first_seen": copy.deepcopy(seen)},
        )

    def read_public_detail(self, ident: str) -> dict:
        return dict(self.read_catalogue_doc()["public_details"].get(ident) or {})

    def save_public_detail(self, ident: str, entry: dict) -> None:
        def _apply(doc: dict):
            details = dict(doc.get("public_details") or {})
            details[ident] = copy.deepcopy(entry)
            return {**doc, "public_details": details}

        self._mutate_setting(
            GATEWAY_CATALOGUE_SETTING,
            {"catalogue": None, "first_seen": {}, "public_details": {}},
            _apply,
        )

    def read_jobs(self) -> dict:
        doc = self._read_setting(GATEWAY_JOBS_SETTING, {"jobs": {}})
        return dict(doc.get("jobs") or {}) if isinstance(doc, dict) else {}

    def save_jobs(self, jobs: dict) -> None:
        self._mutate_setting(
            GATEWAY_JOBS_SETTING,
            {"jobs": {}},
            lambda _doc: {"jobs": copy.deepcopy(jobs)},
        )

    def read_retry_at(self) -> float | None:
        retry_at = self.sync_state.get_retry_after()
        return retry_at if retry_at > 0 else None

    def save_retry_at(self, retry_at: float) -> None:
        self.sync_state.set_retry_after(retry_at)

    def clear_retry_at(self) -> None:
        self.sync_state.clear_retry_after()


class FileGatewayStateBackend:
    """Legacy directory-backed gateway storage, opt-in with ``--allow-file-state``.

    Only offline tests may select it: ``outbox``/``sync_state`` live in this process's
    memory, so a crash loses the idempotency ledger and rate-limit cursor.
    """

    is_pg = False

    def __init__(self, state_dir: Path):
        self.state_dir = state_dir
        self._memory_db = _MemoryRuntimeSettingsDB()
        self.outbox = GoldbachOutboxStore(self._memory_db)
        self.sync_state = GoldbachSyncStateStore(self._memory_db, setting_name=GATEWAY_SYNC_STATE_SETTING_NAME)

    def read_catalogue(self, default=None):
        return read(self.state_dir / "catalogue.json", default)

    def save_catalogue(self, catalogue: dict) -> None:
        save(self.state_dir / "catalogue.json", catalogue)

    def read_first_seen(self) -> dict:
        cache = self.state_dir / "public-details"
        cache.mkdir(exist_ok=True)
        return read(cache / "first-seen.json", {})

    def save_first_seen(self, seen: dict) -> None:
        cache = self.state_dir / "public-details"
        cache.mkdir(exist_ok=True)
        save(cache / "first-seen.json", seen)

    def read_public_detail(self, ident: str) -> dict:
        cache = self.state_dir / "public-details"
        cache.mkdir(exist_ok=True)
        return read(cache / ident, {})

    def save_public_detail(self, ident: str, entry: dict) -> None:
        cache = self.state_dir / "public-details"
        cache.mkdir(exist_ok=True)
        save(cache / ident, entry)

    def read_jobs(self) -> dict:
        return read(self.state_dir / "jobs.json", {})

    def save_jobs(self, jobs: dict) -> None:
        save(self.state_dir / "jobs.json", jobs)

    def read_retry_at(self) -> float | None:
        return read(self.state_dir / SYNC_RETRY_FILE)

    def save_retry_at(self, retry_at: float) -> None:
        save(self.state_dir / SYNC_RETRY_FILE, retry_at)

    def clear_retry_at(self) -> None:
        (self.state_dir / SYNC_RETRY_FILE).unlink(missing_ok=True)


def _resolve_backend(args, db=None):
    resolved_db = db if db is not None else getattr(args, "db", None)
    if resolved_db is not None:
        return PgGatewayStateBackend(resolved_db)
    if getattr(args, "allow_file_state", False):
        return FileGatewayStateBackend(args.state)
    raise GatewayError(DATABASE_REQUIRED_HINT)


def _submission_artifact_digest(head: str, submit_format: str, source_sha256: str, kproof_sha256: str | None) -> str:
    payload = json.dumps([head, submit_format, source_sha256, kproof_sha256 or ""], separators=(",", ":"))
    return digest(payload.encode("utf-8"))


def command(cwd, args, env=None, *, label=None, action=None):
    env = dict(os.environ if env is None else env)
    env.pop("PROOFMESH_TOKEN", None)
    env.update(GIT_TERMINAL_PROMPT="0", GH_PROMPT_DISABLED="1")
    # A -c bootstrap has no meaningful argv[0]/argv[1]; callers pass the label and
    # the official subcommand explicitly so the diagnostic still names both.
    name = label or Path(args[0]).name
    step = action or args[1]
    try:
        p = subprocess.run(
            args,
            cwd=cwd,
            env=env,
            capture_output=True,
            stdin=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            timeout=300,
            check=False,
        )
    except subprocess.TimeoutExpired:
        raise GatewayError(f"{name} {step} timed out") from None
    if p.returncode:
        refused = re.search(r"Desk (claim|submit|status) failed \(([45][0-9]{2})\): ([a-z_]{2,64})\b", p.stderr)
        if refused:
            if refused[1] == "claim" and refused[3] in {
                "handle_already_active",
                "fleet_active_limit",
                "network_active_limit",
            }:
                raise DeskBusy(f"Goldbach claim deferred ({refused[3]})")
            raise GatewayError(f"Goldbach {refused[1]} HTTP {refused[2]} ({refused[3]})")
        detail = (p.stderr or p.stdout or "").strip().splitlines()
        reason = f": {detail[-1][:200]}" if detail else ""
        raise GatewayError(f"{name} {step} failed (exit {p.returncode}){reason}")
    return p.stdout.strip()


def _prepare_submission_tree(repo, target, sources, *, pending):
    """Stage only the leased entry and generated helpers; check a pending tree verbatim."""
    folder = target.removesuffix(".lean")
    if (repo / target).resolve() != repo / target or (repo / folder).resolve() != repo / folder:
        raise GatewayError("invalid proof destination")
    lease = read(repo / ".git/goldbach-lease.json", {})
    base = lease.get("base")
    if base and not re.fullmatch(r"[a-fA-F0-9]{40}", base):
        raise GatewayError("invalid proof checkout baseline")
    if base and command(repo, ["git", "ls-tree", "-r", "--name-only", base, "--", *sources]):
        raise GatewayError("proof destination already exists in the lease baseline")
    if not pending and len(sources) > 1 and (repo / ".git/info/sparse-checkout").is_file():
        command(repo, ["git", "sparse-checkout", "add", "--", "/" + folder + "/"])
    # A revised merge can shrink back to a single file. Retire only helper blobs
    # added on this lease, never a library that was already in the checkout.
    stale = set()
    if base:
        added = command(repo, ["git", "diff", "--cached", "--diff-filter=A", "--name-only", "-z",
                               base, "--", folder])
        stale = {name for name in added.split("\0") if name and name not in sources}
    if any(not re.fullmatch(re.escape(folder) + r"/Part[1-9][0-9]*\.lean", name) for name in stale):
        raise GatewayError("unexpected files in proof helper directory")
    if pending and stale:
        raise GatewayError("pending submission helper set changed")
    for name, content in sources.items():
        path = repo / name
        if path.resolve() != path or not path.is_relative_to(repo):
            raise GatewayError("invalid proof destination")
        if pending:
            if not path.is_file() or path.read_bytes() != content:
                raise GatewayError("pending submission source changed")
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
    if pending:
        return
    if stale:
        command(repo, ["git", "rm", "--", *sorted(stale)])
    command(repo, ["git", "add", "--", *sources])


def official(repo, args, env=None, *, certificate=None):
    try:
        env = dict(os.environ if env is None else env)
        env.setdefault("GOLDBACH_SITE", SITE)
        cli = os.environ.get("PROOFMESH_GOLDBACH_CLI")
        if cli:
            if not Path(cli).is_absolute() or not Path(cli).is_file():
                raise GatewayError("PROOFMESH_GOLDBACH_CLI must point to an absolute standalone CLI path")
            if certificate is not None:
                raise GatewayError("standalone Goldbach CLI requires source submission")
            # The standalone script imports its sibling package, not the task checkout.
            if args[0] == "submit":
                args = [arg for arg in args if arg != "--no-kproof"]
            return command(repo, [sys.executable, "-E", "-s", cli, *args], env,
                           label="Goldbach CLI", action=args[0])
        launcher = ["tools/goldbach.py"]
        label = None
        if certificate:
            # Run the certificate adapter as a module instead of executing the file
            # by path, so a wheel/zipapp install works too. -I keeps the checkout's
            # own tree off sys.path, hence the explicit package root hop.
            launcher = ["-c", KPROOF_LAUNCHER, str(PACKAGE_ROOT), *map(str, certificate)]
            label = "goldbach_kproof_submit"
        return command(repo, [sys.executable, "-I", *launcher, *args], env, label=label, action=args[0])
    except GatewayError as exc:
        if str(exc).startswith("Goldbach "):
            raise
        # Keep the underlying reason: the journal only stores str(exc), and a bare
        # "official submit failed" cannot tell a safety rejection from a broken
        # bootstrap in the target interpreter.
        raise GatewayError(f"official {args[0]} failed: {exc}") from exc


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
    if (
        not GAP.fullmatch(payload["task_id"])
        or len(payload["task_id"]) > 200
        or gap["file"] != "lean/" + payload["module_name"].replace(".", "/") + ".lean"
    ):
        raise GatewayError("invalid official task id or assigned file")
    return payload


def matches(snapshot, payload):
    # Legacy tasks may have omitted Mathlib. Their frozen imports are immutable.
    return snapshot.get("shared_prelude", "") == payload.get("shared_prelude", "") and all(
        snapshot.get(key) == value
        or (key == "imports" and snapshot.get(key) == [name for name in value if name != "Mathlib"])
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
                    delay = 2**attempt
            if delay > remaining_wait or attempt == 3:
                raise CatalogueDeferred(now + delay) from exc
            remaining_wait -= delay
            time.sleep(delay)
        except (OSError, HTTPException) as exc:
            raise GatewayError("official catalogue unavailable") from exc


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


def catalogue_gap(problem, item, registered, revision, cache, *, backend=None):
    ident = item["id"]
    # A statement revision identifies the frozen contract, not a live claim verdict.
    needs_live_status = "claims_closed" not in item and not any(item.get(flag) for flag in CLOSED_STATUSES)
    statement_revision = item.get("statement_sha256")
    if not needs_live_status:
        if registered is not None and registered.get("statement"):
            return registered
        cached = backend.read_public_detail(ident) if backend is not None else read(cache / ident, {})
        if (
            statement_revision
            and cached.get("catalogue_revision") == revision
            and cached.get("revision") == statement_revision
            and cached["gap"].get("id") == ident
        ):
            return cached["gap"]

    gap = public_json(problem, "/api/task?lemma=" + ident)
    if gap["id"] != ident:
        raise GatewayError("catalogue identity mismatch")
    gap["module"] = gap["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
    if registered is not None and registered.get("statement") and contract(registered) != contract(gap):
        raise GatewayError("public detail differs from the published contract")
    record_payload = {"gap": gap, "revision": statement_revision, "catalogue_revision": revision}
    if backend is not None:
        backend.save_public_detail(ident, record_payload)
    else:
        save(cache / ident, record_payload)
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
        if not re.fullmatch(r"[a-z0-9-]+", problem):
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
            for flag in (*CLOSED_STATUSES, "claims_closed", "grace_period"):
                if row.get(flag):
                    metadata[flag] = True
            generated = "-cut-" in ident or any(
                source.get("generated") is True for source in (summary, row, registry_gap or {})
            )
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
            items[ident] = CatalogueItem(
                problem,
                rev,
                registry_gap,
                listed,
                metadata,
                first_seen,
                row.get("points") if listed else prior.get("points"),
                row.get("readiness") if listed else prior.get("readiness"),
            )
    return items


def sync(args, *, db=None):
    """Reconcile published contracts and import the highest-ranked active tasks."""
    backend = _resolve_backend(args, db=db)
    retry_at = backend.read_retry_at()
    if retry_at is not None and time.time() < retry_at:
        raise CatalogueDeferred(retry_at)
    request_json(args, API)
    existing = request_json(args, API + "/catalogue")
    old = backend.read_catalogue({})
    seen = backend.read_first_seen()
    cache = None if backend.is_pg else (args.state / "public-details")
    now = time.time()
    try:
        items = catalogue_items(args, existing, old, seen, now)
    except CatalogueDeferred as exc:
        backend.save_retry_at(exc.retry_at)
        raise
    backend.save_first_seen(seen)
    catalogue = {i: entry for i, entry in old.items() if i in existing}
    delist = getattr(args, "delist_existing", False)
    max_points = getattr(args, "max_points", None)
    limit = getattr(args, "limit", None)
    non_cut_only = getattr(args, "non_cut_only", False)
    existing_only = getattr(args, "existing_only", False)
    selected = skipped = 0

    def rank(ident):
        item = items[ident]
        return (
            "gap" in old.get(ident, {}),
            -(item.first_seen_at or 0),
            item.points if item.points is not None else float("inf"),
            item.metadata["generated"],
            item.readiness != "ready",
            ident,
        )

    for ident in sorted(items, key=rank):
        record = items[ident]
        item = record.metadata
        summary = existing.get(ident)
        generated = item["generated"]
        points = record.points
        pick = (
            record.listed
            and (limit is None or selected < limit)
            and (max_points is None or points is not None and points <= max_points)
            and not (non_cut_only and generated)
        )
        if summary is None and (not pick or existing_only):
            continue
        try:
            gap = catalogue_gap(
                record.problem,
                item,
                record.registered,
                record.revision,
                cache,
                backend=backend if backend.is_pg else None,
            )
            generated = generated or gap.get("generated") is True
            depth = item.get("depth", gap.get("depth"))
            admitted = not generated or eligible_cut_depth(depth)
            claims_closed = item.get("claims_closed", gap.get("claims_closed", False))
            grace_period = bool(
                item.get("grace_period") or gap.get("grace_period") or gap.get("status") == "grace_period"
            )
            finished = any(item.get(key) or gap.get(key) for key in CLOSED_STATUSES)
            inactive = not admitted or not record.listed or bool(claims_closed or grace_period or finished)
            pick = pick and not inactive and not (non_cut_only and generated)
            if summary is None and not pick:
                continue
            payload = contract(gap)
            age = now - record.first_seen_at if record.first_seen_at is not None else 0
            fresh = points is not None and points <= 500 or age < 24 * 3600
            if summary is None:
                request_json(
                    args,
                    API + "/catalogue",
                    {
                        **payload,
                        "catalogue_paused": False,
                        "priority": 60 if fresh else 10,
                        "tags": ["fresh"] if fresh else [],
                    },
                )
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
                if grace_period:
                    cached_gap["grace_period"] = True
                catalogue[ident] = {
                    "problem": record.problem,
                    "root": snapshot["root"],
                    "inactive": inactive,
                    "catalogue_revision": record.revision,
                    "revision": item.get("statement_sha256"),
                    "first_seen_at": record.first_seen_at,
                    "points": points,
                    "generated": generated,
                    "readiness": record.readiness,
                    "gap": cached_gap,
                    "claims_only_pause": bool((claims_closed or grace_period) and not finished),
                }
            else:
                catalogue.pop(ident, None)
        except CatalogueDeferred as exc:
            # Keep completed Host updates, conflict markers and all unvisited entries.
            backend.save_retry_at(exc.retry_at)
            backend.save_catalogue(catalogue)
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
            backend.save_catalogue(catalogue)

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
                backend.save_catalogue(catalogue)
                continue
            if not existing[ident]["catalogue_paused"]:
                request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": True})
            if entry:
                catalogue[ident] = {**entry, "inactive": True, "claims_only_pause": False}
    backend.save_catalogue(catalogue)
    if not skipped and retry_at is not None:
        backend.clear_retry_at()
    backend.sync_state.record_sync_run("full", now=now)
    print(f"Selected {selected} active tasks, skipped {skipped}.")
    return int(bool(skipped))


def sync_priority(args, *, db=None, task_ids=None, max_tasks: int = 32, now: float | None = None) -> dict:
    """Lightweight high-frequency status sync for priority / currently leased tasks.

    Probes individual task details without running a full ``catalogue-status`` or
    paginated ``fetch_active_tasks`` sweep, honoring persisted rate-limit deadlines.
    """
    backend = _resolve_backend(args, db=db)
    stamp = time.time() if now is None else float(now)
    retry_at = backend.read_retry_at()
    if retry_at is not None and stamp < retry_at:
        raise CatalogueDeferred(retry_at)

    plan = request_json(args, API)
    existing = request_json(args, API + "/catalogue")
    catalogue = backend.read_catalogue({})
    jobs = backend.read_jobs()

    ordered_ids: list[str] = []
    seen_ids: set[str] = set()

    def _add(ident: str) -> None:
        if isinstance(ident, str) and GAP.fullmatch(ident) and ident in existing and ident not in seen_ids:
            seen_ids.add(ident)
            ordered_ids.append(ident)

    if task_ids is not None:
        for ident in task_ids:
            _add(ident)
    else:
        if backend.is_pg:
            with backend.db.transaction(write=False) as conn:
                for row in list_priority_sync_tasks(conn, now=stamp, limit=max_tasks):
                    _add(row["task_id"])
        for ident, job in jobs.items():
            if job.get("state") not in TERMINAL:
                _add(ident)
        for ident in plan.get("candidates") or ():
            _add(ident)
        for ident, summary in sorted(
            existing.items(),
            key=lambda kv: (-int(kv[1].get("priority", 0)), kv[0]),
        ):
            if int(summary.get("priority", 0)) >= 50 and not summary.get("catalogue_paused"):
                _add(ident)

    targets = ordered_ids[: max(0, int(max_tasks))]
    checked, paused, reopened, grace_period_ids, solved_ids, errors = [], [], [], [], [], []
    skipped = 0

    for ident in targets:
        summary = existing[ident]
        entry = catalogue.get(ident, {})
        problem = entry.get("problem", "goldbach")
        try:
            gap = public_json(problem, "/api/task?lemma=" + ident)
            if not isinstance(gap, dict) or gap.get("id") != ident:
                raise GatewayError("catalogue identity mismatch")
            if "file" in gap and "module" not in gap:
                gap["module"] = gap["file"].removeprefix("lean/").removesuffix(".lean").replace("/", ".")
            payload = contract(gap)
            snapshot = request_json(args, API + "/" + ident)
            if not matches(snapshot, payload):
                raise GatewayError("frozen task differs from the catalogue")
            checked.append(ident)
            status_name = str(gap.get("status") or "").strip().lower()
            is_solved = any(gap.get(k) for k in SOLVED_STATUSES) or status_name in {
                "proved",
                "resolved",
                "closed",
                "refuted",
            }
            is_grace = bool(
                gap.get("grace_period")
                or status_name == "grace_period"
                or gap.get("answer_review")
                or status_name == "answer_review"
            )
            claims_closed = bool(gap.get("claims_closed", False))
            should_pause = bool(is_solved or is_grace or claims_closed)
            if should_pause and not summary.get("catalogue_paused"):
                request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": True})
                paused.append(ident)
            elif not should_pause and summary.get("catalogue_paused") and entry.get("claims_only_pause"):
                request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": False})
                reopened.append(ident)
            if is_solved:
                solved_ids.append(ident)
            elif is_grace:
                grace_period_ids.append(ident)
            fields = ("id", "module", "file", "imports", "statement", "answer_review")
            cached_gap = {k: gap[k] for k in fields if k in gap}
            cached_gap["claims_closed"] = claims_closed
            if "depth" in gap:
                cached_gap["depth"] = gap["depth"]
            elif "depth" in entry.get("gap", {}):
                cached_gap["depth"] = entry["gap"]["depth"]
            if is_grace:
                cached_gap["grace_period"] = True
            catalogue[ident] = {
                **entry,
                "problem": problem,
                "root": snapshot["root"],
                "inactive": should_pause,
                "gap": cached_gap,
                "claims_only_pause": bool((claims_closed or is_grace) and not is_solved),
            }
        except CatalogueDeferred as exc:
            backend.save_retry_at(exc.retry_at)
            backend.save_catalogue(catalogue)
            raise
        except HTTPError as exc:
            if exc.code not in (400, 404, 409, 422):
                raise
            errors.append(f"{ident}: HTTP {exc.code}")
            skipped += 1
        except (KeyError, ValueError) as exc:
            diagnostic = str(exc) if isinstance(exc, GatewayError) else type(exc).__name__
            errors.append(f"{ident}: {diagnostic}")
            skipped += 1

    if targets or catalogue:
        backend.save_catalogue(catalogue)
    if not skipped and retry_at is not None:
        backend.clear_retry_at()
    backend.sync_state.record_sync_run(
        "priority",
        checked=len(checked),
        grace_pauses=len(grace_period_ids),
        retirements=len(solved_ids),
        now=stamp,
    )
    return {
        "tier": "priority",
        "checked": checked,
        "paused": paused,
        "reopened": reopened,
        "grace_period": grace_period_ids,
        "solved": solved_ids,
        "skipped": skipped,
        "errors": errors,
    }


class Gateway:
    def __init__(
        self,
        args,
        *,
        db=None,
        outbox: GoldbachOutboxStore | None = None,
        base_backoff: float | None = None,
        max_backoff: float = DEFAULT_MAX_BACKOFF_SECONDS,
        jitter_ratio: float = DEFAULT_JITTER_RATIO,
    ):
        self.args = args
        self.backend = _resolve_backend(args, db=db)
        self.outbox = outbox if outbox is not None else self.backend.outbox
        self._enforce_outbox_backoff = bool(self.backend.is_pg or outbox is not None or base_backoff is not None)
        self._outbox_base_backoff = (
            float(base_backoff)
            if base_backoff is not None
            else (DEFAULT_BASE_BACKOFF_SECONDS if self._enforce_outbox_backoff else 0.0)
        )
        self._outbox_max_backoff = float(max_backoff)
        self._outbox_jitter_ratio = float(jitter_ratio)
        catalogue = self.backend.read_catalogue()
        if catalogue is None:
            raise GatewayError("run goldbach-gateway sync first")
        # Legacy catalogues predate the depth check. Existing submission receipts
        # can still be polled until sync confirms which tasks may acquire leases.
        self.catalogue = {
            key: entry
            for key, entry in catalogue.items()
            if not entry.get("refresh_failed")
            and (
                entry.get("generated") is False
                and "-cut-" not in key
                or eligible_cut_depth(entry.get("gap", {}).get("depth"))
            )
        }
        self.jobs = self.backend.read_jobs()
        for job in self.jobs.values():
            # Older journals overwrote the receipt version when skipping identical source.
            if job.get("diagnostic") == "证明与主站已拒绝的提交相同" and job["state"] == "rejected":
                job.update(
                    skipped_version=job["version"],
                    version=0,
                    diagnostic=f"合并版本 {job['version']} 源码相同，已跳过。原回执版本未记录",
                )
            pending = job["resume_state"] if job["state"] == "blocked" else job["state"]
            if pending == "submitting" and job.get("previous_id") == job["submission_id"]:
                job["submission_id"] = ""

    def outbox_metrics(self) -> dict:
        return self.outbox.metrics()

    def manual_retry(self, ident: str) -> None:
        """Resume the recorded checkout, rotating only a failed, unbound claim."""
        job = self.jobs[ident]
        if job["state"] != "blocked":
            raise GatewayError("task is not blocked")
        resume = job["resume_state"]
        updates = {}
        if resume == "claiming":
            attempt = job.get("attempt", 0)
            scope = f"attempt-{attempt}:{job['account'].lower()}"
            key = make_idempotency_key("claim", ident, attempt_scope=scope)
            entry = self.outbox.get(key)
            if entry and entry["state"] == OutboxState.FAILED_TERMINAL.value:
                git_dir = self.checkout_path(ident) / ".git"
                if any((git_dir / name).exists() for name in LEASE_FILES):
                    self.outbox.reopen_for_manual_retry(key)
                else:
                    updates.update(attempt=attempt + 1, claim_outbox_key="")
        elif resume == "submitting" and job.get("outbox_key"):
            key = job["outbox_key"]
            entry = self.outbox.get(key)
            if entry and entry["state"] == OutboxState.FAILED_TERMINAL.value:
                # step() checks the official receipt before any further upload.
                self.outbox.reopen_for_manual_retry(key)
            elif entry and entry["state"] in {OutboxState.REMOTE_ACCEPTED.value, OutboxState.RECONCILED.value}:
                if entry.get("remote_ref"):
                    resume = "submitted"
                    updates["submission_id"] = entry["remote_ref"]
                    self.outbox.mark_reconciled(key, remote_ref=entry["remote_ref"], reason="manual_retry_receipt")
        self.record(ident, state=resume, failures=0, diagnostic="", **updates)

    def record(self, ident, *, accepted_status=None, **fields):
        current_state = self.jobs.get(ident, {}).get("state")
        if "state" in fields:
            validate_gateway_transition(current_state, fields["state"])
        updated = {**self.jobs.get(ident, {}), **fields, "updated": time.time()}
        jobs = {**self.jobs, ident: updated}
        if accepted_status is not None and os.environ.get("PROOFMESH_POINTS_ENABLED") == "1":
            from .goldbach_points import freeze

            if not self.backend.is_pg or ident not in self.catalogue:
                raise GatewayError("points require a PostgreSQL gateway and registered task")
            with self.backend.db.transaction() as conn:
                freeze(conn, self.catalogue[ident]["problem"], ident, accepted_status, updated["updated"])
                self.backend.save_jobs(jobs)
        else:
            self.backend.save_jobs(jobs)
        self.jobs.setdefault(ident, {}).update(updated)
        if fields.get("state") in CLOSED_LEASE:
            self.clean_checkout(self.checkout_path(ident))
        elif fields.get("state") == "blocked" and fields.get("resume_state") == "claiming":
            self.clean_checkout(self.checkout_path(ident), preserve_lease=True)

    def _reconcile_outbox_accepted(
        self,
        outbox_key: str | None,
        *,
        remote_ref: str = "",
        recovered: bool = False,
        reason: str = "reconciled",
    ) -> None:
        if not outbox_key:
            return
        entry = self.outbox.get(outbox_key)
        if entry is None:
            return
        now = time.time()
        state = entry["state"]
        if state in {OutboxState.DISPATCHING.value, OutboxState.FAILED_RETRYABLE.value}:
            self.outbox.record_remote_accepted(
                outbox_key,
                remote_ref=remote_ref,
                recovered=recovered,
                reason=reason,
                now=now,
            )
            self.outbox.mark_reconciled(outbox_key, remote_ref=remote_ref, reason=reason, now=now)
        elif state == OutboxState.REMOTE_ACCEPTED.value:
            self.outbox.mark_reconciled(outbox_key, remote_ref=remote_ref, reason=reason, now=now)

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
                command(
                    self.args.state,
                    [
                        "git",
                        "clone",
                        "--reference-if-able",
                        str(self.args.repo),
                        "--no-checkout",
                        "--branch",
                        "main",
                        "--depth",
                        "1",
                        "--single-branch",
                        UPSTREAM,
                        str(clone),
                    ],
                )
                command(clone, ["git", "sparse-checkout", "set", "--no-cone", "/tools/"])
                command(clone, ["git", "checkout", "main"])
                clone.rename(path)
        return path

    @staticmethod
    def eligible(task, entry, account, *, registered=False):
        resume = registered and entry.get("claims_only_pause") and task.get("dispatch_enabled", True)
        return (
            task["backend"] == "lean"
            and task["mode"] != "disabled"
            and (resume or not (entry["inactive"] or task.get("catalogue_paused")))
            and task["account"].lower() == account.lower()
            and task["root"] == entry["root"]
            and matches(task, contract(entry["gap"]))
            and bool(task["source"] or (task["mode"] == "on_progress" and task["progress"]))
        )

    def reconcile(self, ident, job, repo, env):
        """Return the official state when an interrupted upload needs reconciliation."""
        status = json.loads(official(repo, ["status", "--json"], env))
        if (
            status.get("gap") != ident
            or status.get("kind") != "prove"
            or status.get("handle", "").lower() != job["account"].lower()
        ):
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
            uploaded = (
                receipt.get("uploaded")
                and receipt.get("head") == job["head"]
                and receipt.get("submission_id") == status.get("submission_id")
            )
            previous_rejection = (
                remote == "rejected"
                and job["previous_id"]
                and status.get("submission_id") == job["previous_id"]
            )
            if remote == "working" or previous_rejection:
                # A local receipt may be newer than this status. A new remote ID also confirms registration.
                remote_id = status.get("submission_id")
                local_registration = (
                    receipt.get("head") == job["head"] and receipt.get("submission_id") != job["previous_id"]
                )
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
        sub_id = status.get("submission_id") or job["submission_id"]
        prior_state = job["state"]
        outbox_key = job.get("outbox_key")
        self.record(
            ident,
            state=remote,
            accepted_status=status if remote == "accepted" else None,
            diagnostic=diagnostic[:512],
            submission_id=sub_id,
            published_sha=status.get("published_sha") or "",
        )
        if prior_state == "submitting" and remote in {
            "submitted",
            "checking",
            "kernel_verified",
            "accepted",
            "rejected",
        }:
            self._reconcile_outbox_accepted(
                outbox_key,
                remote_ref=sub_id,
                recovered=True,
                reason=f"status_confirmed_{remote}",
            )
        return False

    @staticmethod
    def _check_claim_format(task):
        if task.get("submit_format") == "kproof" and os.environ.get("PROOFMESH_GOLDBACH_CLI"):
            raise GatewayError("standalone Goldbach CLI requires source submission")

    def ensure_lease(self, ident, job, entry, repo, env):
        lease_file = repo / ".git/goldbach-lease.json"
        lease = read(lease_file)
        attempt_scope = f"attempt-{job.get('attempt', 0)}:{job['account'].lower()}"
        claim_key = make_idempotency_key("claim", ident, attempt_scope=attempt_scope)
        if not lease:
            if job["state"] != "claiming":
                raise GatewayError("bound checkout has no official lease")
            current = self.policy(ident)
            if not self.eligible(current, entry, job["account"]):
                return False
            self._check_claim_format(current)
            now = time.time()
            prior = self.outbox.get(claim_key)
            if prior is not None:
                prior_state = prior["state"]
                if prior_state == OutboxState.FAILED_TERMINAL.value:
                    raise GatewayError(prior["last_error"] or "Goldbach claim permanently rejected")
                if (
                    self._enforce_outbox_backoff
                    and prior_state == OutboxState.FAILED_RETRYABLE.value
                    and now < float(prior.get("next_retry_at", 0.0))
                ):
                    raise DeskBusy("Goldbach claim deferred by outbox backoff")
                if prior_state == OutboxState.DISPATCHING.value:
                    self.outbox.record_failure(
                        claim_key,
                        TimeoutError("claim interrupted mid-dispatch"),
                        base_backoff=0.0,
                        max_backoff=0.0,
                        jitter_ratio=0.0,
                        now=now,
                    )
            if (repo / ".git/info/sparse-checkout").is_file():
                # Anchor the gitignore-style pattern to this exact proof path.
                target = re.sub(r"([*?\[\\ ])", r"\\\1", entry["gap"]["file"])
                command(repo, ["git", "sparse-checkout", "add", "--", "/" + target])
            self.outbox.enqueue_intent(
                "claim",
                ident,
                attempt_scope=attempt_scope,
                payload={"problem": entry["problem"], "account": job["account"]},
                now=now,
            )
            _, acquired = self.outbox.begin_dispatch(claim_key, now=now, reason="gateway_claim")
            if not acquired and self._enforce_outbox_backoff:
                raise DeskBusy("Goldbach claim already in progress or deferred")
            try:
                official(repo, ["claim", ident, "--problem", entry["problem"]], env)
            except (DeskBusy, TimeoutError, URLError, GatewayError, OSError) as exc:
                self.outbox.record_failure(
                    claim_key,
                    exc,
                    base_backoff=self._outbox_base_backoff,
                    max_backoff=self._outbox_max_backoff,
                    jitter_ratio=self._outbox_jitter_ratio,
                    now=time.time(),
                )
                raise
            lease = read(lease_file)
        if (
            not lease
            or lease["handle"].lower() != job["account"].lower()
            or lease.get("kind", "prove") != "prove"
            or lease.get("problem", "goldbach") != entry["problem"]
            or contract(lease["gap"]) != contract(entry["gap"])
            or command(repo, ["git", "branch", "--show-current"]) != lease["branch"]
        ):
            raise GatewayError("official lease differs from the frozen task or account")
        if job["state"] == "claiming":
            now = time.time()
            existing_outbox = self.outbox.get(claim_key)
            if existing_outbox is not None and existing_outbox["state"] in {
                OutboxState.DISPATCHING.value,
                OutboxState.FAILED_RETRYABLE.value,
            }:
                self.outbox.record_remote_accepted(
                    claim_key,
                    remote_ref=str(lease.get("branch") or ident),
                    recovered=(existing_outbox["state"] == OutboxState.FAILED_RETRYABLE.value),
                    reason="lease_present",
                    now=now,
                )
            self.record(ident, state="claimed", lease_checked_at=now, claim_outbox_key=claim_key)
            self._reconcile_outbox_accepted(
                claim_key,
                remote_ref=str(lease.get("branch") or ident),
                reason="claimed_recorded",
            )
        return True

    def submit(self, ident, job, task, entry, repo, env, *, registered=False, sources=None):
        account = job["account"]
        submit_format = task.get("submit_format", "source")
        target = entry["gap"]["file"]
        if sources is None:
            sources = self._submission_sources(task, entry)
        rejected_format = job.get("submit_format", "source")
        pending = job["state"] == "submitting"
        if pending and (task["merge_version"] != job["version"]
                        or command(repo, ["git", "rev-parse", "HEAD"]) != job["head"]):
            raise GatewayError("pending submission version changed")
        _prepare_submission_tree(repo, target, sources, pending=pending)
        proof_paths = [target, target.removesuffix(".lean")]
        if pending:
            model, harness = job["model"], job["harness"]
        else:
            commit = [
                "git",
                "-c",
                "user.name=" + account,
                "-c",
                "user.email=" + account + "@users.noreply.github.com",
                "commit",
            ]
            changed = command(repo, ["git", "diff", "--cached", "--name-only", "-z", "--", *proof_paths])
            if changed:
                command(repo, [*commit, "-m", "Prove " + ident, "--", *changed.rstrip("\0").split("\0")])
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
            if (
                bundle["status"] != "READY"
                or bundle["merge_version"] != task["merge_version"]
                or bundle["lean"] != task["source"]
                or bundle["module"] != task["module_name"]
                or bundle["statement"] != task["frozen_statement"]
            ):
                return
            proof = base64.b64decode(bundle["kproof"], validate=True)
            if (
                not len(KPROOF_MAGIC) < len(proof) <= MAX_KPROOF_BYTES
                or not proof.startswith(KPROOF_MAGIC)
                or digest(proof) != bundle["kproof_sha256"]
                or digest(task["source"].encode()) != bundle["source_sha256"]
            ):
                raise GatewayError("KProof 与当前提交的源码或摘要不匹配")
            kproof_sha256 = bundle["kproof_sha256"]
            if registered and job.get("kproof_sha256") and job["kproof_sha256"] != kproof_sha256:
                return
        # Re-read authorization and the verified version after checkout and certificate preparation.
        same_attempt = job["state"] == "submitting" and submit_format == job.get("submit_format", "source")
        current = self.policy(ident, submit_format=submit_format) if registered else self.policy(ident)
        if (
            not self.eligible(current, entry, account, registered=registered)
            or current["merge_version"] != task["merge_version"]
            or current["source"] != task["source"]
            or current.get("submit_format", "source") != submit_format
        ):
            return
        if job["state"] == "rejected":
            if (
                rejected_format == submit_format
                and job.get("kproof_sha256") == kproof_sha256
                and (
                    current["merge_version"] == job["version"]
                    or job["head"]
                    and not command(repo, ["git", "diff", "--name-only", job["head"], head, "--", *proof_paths])
                )
            ):
                contents = "源码和证书" if kproof_sha256 else "源码"
                self.record(
                    ident,
                    state="rejected",
                    head=job["head"],
                    submission_id=job["submission_id"],
                    version=job["version"],
                    skipped_version=current["merge_version"],
                    submit_format=rejected_format,
                    kproof_sha256=kproof_sha256,
                    diagnostic=f"合并版本 {current['merge_version']} 与主站已拒绝的{contents}相同，已跳过",
                )
                return
            if head == job["head"]:
                # The official CLI returns the old receipt when the commit has not changed.
                command(repo, [*commit, "--allow-empty", "-m", f"Submit {ident} as {submit_format}"])
                head = command(repo, ["git", "rev-parse", "HEAD"])

        now = time.time()
        source_sha = digest(task["source"].encode())
        artifact_digest = _submission_artifact_digest(head, submit_format, source_sha, kproof_sha256)
        outbox_entry, _ = self.outbox.enqueue_intent(
            "submit",
            ident,
            artifact_sha256=artifact_digest,
            payload={
                "version": current["merge_version"],
                "head": head,
                "submit_format": submit_format,
            },
            now=now,
        )
        outbox_key = outbox_entry["idempotency_key"]
        outbox_state = outbox_entry["state"]
        if outbox_state == OutboxState.RECONCILED.value:
            return
        if outbox_state == OutboxState.REMOTE_ACCEPTED.value:
            self.record(ident, state="submitted", failures=0, submission_id=outbox_entry["remote_ref"])
            self.outbox.mark_reconciled(outbox_key, remote_ref=outbox_entry["remote_ref"], reason="recovered_local_commit", now=now)
            return
        if outbox_state == OutboxState.FAILED_TERMINAL.value:
            raise GatewayError(outbox_entry["last_error"] or "Goldbach submit permanently rejected")
        if outbox_state == OutboxState.DISPATCHING.value:
            outbox_entry = self.outbox.record_failure(
                outbox_key,
                TimeoutError("submit interrupted mid-dispatch"),
                base_backoff=0.0,
                max_backoff=0.0,
                jitter_ratio=0.0,
                now=now,
            )
            if outbox_entry["state"] == OutboxState.FAILED_TERMINAL.value:
                raise GatewayError(outbox_entry["last_error"] or "Goldbach submit retry budget exhausted")
        if (
            self._enforce_outbox_backoff
            and outbox_entry["state"] == OutboxState.FAILED_RETRYABLE.value
            and now < float(outbox_entry.get("next_retry_at", 0.0))
        ):
            return

        failures = job.get("failures", 0) if same_attempt else 0
        # Keep the last receipt for reconciliation until the desk issues one for this attempt.
        previous_id = job["submission_id"] or job.get("previous_id", "")
        previous_version = job["version"] if job["submission_id"] else job.get("previous_version", 0)
        previous_format = rejected_format if job["submission_id"] else job.get("previous_format", "source")
        previous_kproof_sha256 = job.get("kproof_sha256") if job["submission_id"] else job.get("previous_kproof_sha256")
        self.record(
            ident,
            state="submitting",
            head=head,
            model=model,
            harness=harness,
            failures=failures,
            previous_id=previous_id,
            previous_version=previous_version,
            previous_format=previous_format,
            previous_kproof_sha256=previous_kproof_sha256,
            submission_id="",
            kproof_sha256=kproof_sha256,
            version=current["merge_version"],
            skipped_version=0,
            diagnostic="",
            submit_format=submit_format,
            outbox_key=outbox_key,
            outbox_uuid=outbox_entry["submission_uuid"],
        )
        _, acquired = self.outbox.begin_dispatch(outbox_key, now=now, reason="gateway_submit")
        if not acquired and self._enforce_outbox_backoff:
            return
        args = ["submit", "--model", model, "--harness", harness]
        try:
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
        except (TimeoutError, URLError, GatewayError, OSError, KeyError, TypeError) as exc:
            self.outbox.record_failure(
                outbox_key,
                exc,
                base_backoff=self._outbox_base_backoff,
                max_backoff=self._outbox_max_backoff,
                jitter_ratio=self._outbox_jitter_ratio,
                now=time.time(),
            )
            raise
        sub_id = receipt["submission_id"]
        self.outbox.record_remote_accepted(outbox_key, remote_ref=sub_id, reason="upload_confirmed", now=time.time())
        self.record(ident, state="submitted", failures=0, submission_id=sub_id)
        self.outbox.mark_reconciled(outbox_key, remote_ref=sub_id, reason="submitted_recorded", now=time.time())

    def report_progress(
        self,
        ident: str,
        *,
        progress_digest: str,
        dispatch,
        probe_remote=None,
        local_commit=None,
        detail: str = "",
        now: float | None = None,
    ) -> tuple[dict, str]:
        """Idempotently report progress to Goldbach main site via the PG outbox."""
        reconciler = OutboxReconciler(
            self.outbox,
            base_backoff=self._outbox_base_backoff,
            max_backoff=self._outbox_max_backoff,
            jitter_ratio=self._outbox_jitter_ratio,
        )
        return reconciler.execute(
            action="report_progress",
            task_id=ident,
            artifact_sha256=progress_digest,
            payload={"detail": detail[:256]},
            dispatch=dispatch,
            probe_remote=probe_remote,
            local_commit=local_commit,
            now=time.time() if now is None else now,
        )

    def release_lease(
        self,
        ident: str,
        *,
        reason: str = "released",
        dispatch=None,
        probe_remote=None,
        now: float | None = None,
    ) -> tuple[dict, str]:
        """Idempotently release an external Goldbach lease via the PG outbox."""
        job = self.jobs.get(ident, {})
        attempt_scope = f"attempt-{job.get('attempt', 0)}:{reason}"
        repo = self.checkout_path(ident)

        def _default_dispatch(entry):
            env = account_env(self.args.repo, job["account"])
            official(repo, ["release", "--reason", reason], env)
            return entry["submission_uuid"]

        def _default_probe(_entry):
            env = account_env(self.args.repo, job["account"])
            status = json.loads(official(repo, ["status", "--json"], env))
            if status.get("gap") == ident and status.get("state") in {"released", "expired"}:
                return RemoteProbeResult(accepted=True, remote_ref=status.get("state", "released"))
            return RemoteProbeResult(accepted=False)

        def _commit(_entry):
            if ident in self.jobs and self.jobs[ident].get("state") not in CLOSED_LEASE:
                self.record(ident, state="released", diagnostic=reason[:512])

        reconciler = OutboxReconciler(
            self.outbox,
            base_backoff=self._outbox_base_backoff,
            max_backoff=self._outbox_max_backoff,
            jitter_ratio=self._outbox_jitter_ratio,
        )
        return reconciler.execute(
            action="release",
            task_id=ident,
            attempt_scope=attempt_scope,
            payload={"reason": reason[:256]},
            dispatch=dispatch or _default_dispatch,
            probe_remote=probe_remote or _default_probe,
            local_commit=_commit,
            now=time.time() if now is None else now,
        )

    @staticmethod
    def _submission_sources(task, entry):
        try:
            return submission_sources(entry["gap"]["file"], task["source"], task.get("submit_format", "source"))
        except ValueError as exc:
            raise GatewayError(str(exc)) from exc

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
        if (
            state == "submitting"
            and not registered
            and (
                task["merge_version"] > job["version"]
                or remote == "rejected"
                and task.get("submit_format", "source") != pending_format
            )
        ):
            # Keep the journal intact until submit has revalidated and prepared the replacement.
            if remote == "rejected":
                receipt = read(repo / ".git/goldbach-lease.json", {}).get("requested", {})
                rejected_head = receipt.get("head") if receipt.get("submission_id") == job["previous_id"] else None
                job = {
                    **job,
                    "state": "rejected",
                    "head": rejected_head,
                    "submission_id": job["previous_id"],
                    "version": job.get("previous_version", 0),
                    "submit_format": job.get("previous_format", "source"),
                    "kproof_sha256": job.get("previous_kproof_sha256"),
                }
            else:
                job = {**job, "state": "claimed"}
        # Do not consume a Desk lease for a legacy merge that cannot be split.
        sources = self._submission_sources(task, entry) if task["source"] else None
        if not job or state == "expired":
            self._check_claim_format(task)
            # Journal the new checkout before claiming. A restart must never reuse an expired lease.
            attempt = job.get("attempt", 0) + 1 if state == "expired" else 0
            if state == "expired":
                self.clean_checkout(self.checkout_path(ident))
            self.jobs[ident] = {}
            self.record(
                ident,
                state="claiming",
                attempt=attempt,
                account=account,
                root=entry["root"],
                version=0,
                submission_id="",
                published_sha="",
            )
            job = self.jobs[ident]
        if not poll:
            env = account_env(self.args.repo, account)
            repo = self.checkout(self.checkout_path(ident))
        if self.ensure_lease(ident, job, entry, repo, env) and task["source"]:
            self.submit(ident, job, task, entry, repo, env, registered=registered, sources=sources)

    def cycle(self):
        cycle_started = time.monotonic()
        for ident, job in self.jobs.items():
            # Retired attempts no longer own a lease.
            attempt = job.get("attempt", 0)
            for expired_attempt in range(attempt):
                self.clean_checkout(self.checkout_path(ident, expired_attempt))
            if job["state"] in CLOSED_LEASE:
                self.clean_checkout(self.checkout_path(ident))
        plan = self.policy()
        existing = [i for i, j in self.jobs.items() if j["state"] not in TERMINAL | {"blocked"}]
        fresh = []
        if plan["account"] and plan["mode"] != "disabled":
            fresh = [
                i
                for i in plan["candidates"]
                if self.jobs.get(i, {}).get("state") in {None, "expired"}
                and i in self.catalogue
                and not self.catalogue[i]["inactive"]
            ]
        cooldown = max(
            (j.get("retry_after", 0) for j in self.jobs.values() if j["account"].lower() == plan["account"].lower()),
            default=0,
        )
        for ident in [*existing, *fresh]:
            state = self.jobs.get(ident, {}).get("state")
            if state == "claiming" and (self.checkout_path(ident) / ".git/goldbach-lease.json").is_file():
                # The official CLI saved the lease before we journaled it. Poll with its owner
                # before applying the configured account, claim cooldown, or catalogue policy.
                job_obj = self.jobs[ident]
                attempt_scope = f"attempt-{job_obj.get('attempt', 0)}:{job_obj['account'].lower()}"
                claim_key = make_idempotency_key("claim", ident, attempt_scope=attempt_scope)
                self.record(ident, state="claimed", lease_checked_at=0, retry_after=0, claim_outbox_key=claim_key)
                self._reconcile_outbox_accepted(
                    claim_key,
                    remote_ref=ident,
                    recovered=True,
                    reason="recovered_local_lease",
                )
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
        report_payload = {
            "jobs": [
                {
                    "task": i,
                    "diagnostic": self.jobs[i].get("diagnostic", ""),
                    **{k: self.jobs[i][k] for k in fields},
                }
                for i in recent
            ]
        }
        if self.backend.is_pg:
            report_payload["outbox"] = self.outbox.metrics()
        try:
            request_json(self.args, API + "/report", report_payload)
        except HTTPError as exc:
            if is_checkpoint_enabled():
                emit_checkpoint(
                    service="goldbach-gateway",
                    layer="gateway",
                    flow="goldbach_sync",
                    stage="gb.gateway.cycle.done",
                    outcome="error",
                    elapsed_ms=(time.monotonic() - cycle_started) * 1000.0,
                    error_code=f"HTTP_{exc.code}",
                    anomaly_flags=["gateway_host_404"] if exc.code == 404 else [],
                    detail={
                        "is_pg": self.backend.is_pg,
                        "existing_count": len(existing),
                        "fresh_count": len(fresh),
                        "http_status": exc.code,
                    },
                )
            raise
        if is_checkpoint_enabled():
            emit_checkpoint(
                service="goldbach-gateway",
                layer="gateway",
                flow="goldbach_sync",
                stage="gb.gateway.cycle.done",
                outcome="ok",
                elapsed_ms=(time.monotonic() - cycle_started) * 1000.0,
                detail={
                    "is_pg": self.backend.is_pg,
                    "existing_count": len(existing),
                    "fresh_count": len(fresh),
                    "reported_jobs": len(report_payload["jobs"]),
                },
            )


def delist_all(args):
    request_json(args, API)
    paused = 0
    for ident, entry in request_json(args, API + "/catalogue").items():
        if GAP.fullmatch(ident) and not entry["catalogue_paused"]:
            request_json(args, API + "/catalogue/" + ident, {"catalogue_paused": True})
            paused += 1
    print(f"Paused {paused} Goldbach tasks.")
    return 0


def main(argv=None):
    import fcntl  # The gateway runs on a dedicated POSIX machine.

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("sync", "sync-priority", "run", "once", "retry", "delist-all"))
    parser.add_argument("--state", type=Path, required=True, help="private gateway directory outside all checkouts")
    parser.add_argument("--repo", type=Path, required=True, help="trusted official Goldbach main checkout")
    parser.add_argument("--url", required=True, help="ProofMesh Host URL")
    parser.add_argument(
        "--database-url",
        "--db",
        dest="db_url",
        default=os.environ.get("PROOFMESH_DATABASE_URL") or None,
        help=(
            "PostgreSQL DSN for gateway state (defaults to PROOFMESH_DATABASE_URL); "
            "required for sync/sync-priority/run/once/retry"
        ),
    )
    parser.add_argument("--allow-file-state", action="store_true", help=FILE_STATE_HELP)
    parser.add_argument("--task", help="blocked gap to retry")
    parser.add_argument("--interval", type=int, default=60)
    parser.add_argument(
        "--sync-interval",
        type=int,
        default=86400,
        help="seconds between catalogue updates in run mode, 0 for explicit sync only",
    )
    parser.add_argument(
        "--priority-sync-interval",
        type=int,
        default=0,
        help="seconds between lightweight priority/leased status syncs in run mode, 0 to disable",
    )
    parser.add_argument(
        "--existing-only",
        action="store_true",
        help="refresh catalogue entries for tasks already on the Host without importing new tasks",
    )
    parser.add_argument("--problem", action="append", help="desk to sync (repeatable, default: all desks)")
    parser.add_argument("--max-points", type=int, help="select only active tasks up to this point value")
    parser.add_argument("--non-cut-only", action="store_true", help="select only non-generated tasks")
    parser.add_argument("--limit", type=int, help="maximum active tasks selected across all desks")
    parser.add_argument("--delist-existing", action="store_true", help="pause every unselected Goldbach task on the Host")
    args = parser.parse_args(argv)
    if args.limit is not None and args.limit < 0:
        parser.error("--limit must be non-negative")
    if args.action in DB_REQUIRED_ACTIONS and not args.db_url and not args.allow_file_state:
        parser.error(DATABASE_REQUIRED_HINT)
    args.token = os.environ.get("PROOFMESH_TOKEN")
    validate_host_url(args.url, secure_for="Goldbach gateway")
    if not args.token or args.interval < 1 or args.sync_interval < 0 or args.priority_sync_interval < 0:
        parser.error("set PROOFMESH_TOKEN to a Host administrator credential and use a positive interval")
    args.state, args.repo = args.state.resolve(), args.repo.resolve()
    if args.state.is_relative_to(args.repo) or args.repo.is_relative_to(args.state):
        parser.error("use separate directories for the public checkout and private gateway state")
    args.state.mkdir(mode=0o700, parents=True, exist_ok=True)
    if args.state.stat().st_mode & 0o077:
        parser.error("the gateway state directory must be private (0700)")
    with (args.state / "gateway.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not args.db_url:
            host_file = args.state / "host.json"
            if read(host_file, args.url.rstrip("/")) != args.url.rstrip("/"):
                parser.error("gateway state belongs to another Host")
            save(host_file, args.url.rstrip("/"))
        db_ctx = closing(ProofMeshDB(args.db_url)) if args.db_url else _null_context()
        with db_ctx as db:
            args.db = db
            if args.action == "delist-all":
                return delist_all(args)
            if args.action == "sync":
                return sync(args)
            if args.action == "sync-priority":
                report = sync_priority(args)
                print(json.dumps(report, ensure_ascii=False), flush=True)
                return int(bool(report["skipped"]))
            if args.action == "retry":
                gateway = Gateway(args)
                job = gateway.jobs.get(args.task)
                if not job or job["state"] != "blocked":
                    parser.error("--task must identify a blocked gateway job")
                gateway.manual_retry(args.task)
                return 0
            retry_sync_at = 0
            retry_partial = False
            catalog = args.state / "catalogue.json"
            backend = _resolve_backend(args)
            last_priority_sync_at = (
                backend.sync_state.snapshot()["last_priority_sync_at"]
                if args.action == "run" and backend.is_pg
                else 0
            )
            while True:
                try:
                    pending = backend.read_retry_at() if args.action == "run" else None
                    has_catalogue = (
                        backend.read_catalogue() is not None if backend.is_pg else catalog.exists()
                    )
                    full_due = (
                        args.sync_interval
                        and (
                            time.time() - backend.sync_state.snapshot()["last_full_sync_at"] >= args.sync_interval
                            if backend.is_pg
                            else (catalog.exists() and time.time() - catalog.stat().st_mtime >= args.sync_interval)
                        )
                    )
                    if (
                        args.action == "run"
                        and time.time() >= max(retry_sync_at, pending or 0)
                        and (pending is not None or retry_partial or not has_catalogue or full_due)
                    ):
                        retry_sync_at = time.time() + 300
                        try:
                            retry_partial = bool(sync(args))
                        except CatalogueDeferred as exc:
                            retry_sync_at = 0  # The persisted deadline governs the next attempt.
                            retry_partial = False
                            print(exc, file=sys.stderr)
                        except (URLError, TimeoutError, GatewayError):
                            print("Catalogue refresh failed; retry in five minutes.", file=sys.stderr)
                    elif (
                        args.action == "run"
                        and args.priority_sync_interval > 0
                        and has_catalogue
                        and time.time() >= (pending or 0)
                        and time.time() - last_priority_sync_at >= args.priority_sync_interval
                    ):
                        last_priority_sync_at = time.time()
                        try:
                            sync_priority(args)
                        except CatalogueDeferred as exc:
                            print(exc, file=sys.stderr)
                        except (URLError, TimeoutError, GatewayError):
                            print("Priority status sync failed; will retry on next tick.", file=sys.stderr)
                    if (
                        (backend.read_catalogue() is not None if backend.is_pg else catalog.exists())
                        or args.action == "once"
                    ):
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


@contextmanager
def _null_context():
    yield None
