"""Shared lightweight runtime and contract helpers for Goldbach external sync/gateway."""

from __future__ import annotations

from collections import OrderedDict
from contextlib import contextmanager
from contextvars import ContextVar
import json
import os
from pathlib import Path
import re
import sys
import tempfile
from textwrap import indent
import time
import unicodedata
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request
import uuid

from .guard import check_lean_source
from .http_transport import build_opener
from .verifier_contract import NO_VERIFIER_CAPACITY

MODULE = re.compile(r"Conjectures\.[A-Z][A-Za-z0-9]*\.[A-Z][A-Za-z0-9]*")
IDENT = re.compile(r"[A-Za-z][A-Za-z0-9_]{0,79}")
GOLDBACH_GAP_ID = re.compile(r"L-[a-z0-9]+(?:-[a-z0-9]+)*")
GITHUB_LOGIN = re.compile(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?")
CATALOGUE_PAUSE_TAG = "goldbach:catalogue-paused"

GATEWAY_AGENT = "goldbach-gateway:auto"
FALLBACK_TAG = "goldbach-fallback"
GOLDBACH_STANDBY = "GOLDBACH_STANDBY"
HANDOFF_GRACE_SECONDS = 300
DEFAULT_ACTIVE_LIMIT = 8
DEFAULT_DRAFT_LIMIT = 32
# Mirrors rust/crates/pm-service/src/auth/mod.rs::VERIFIER_ROLES: draft_verifier
# tokens are legal members and must not break planner/owner validation.
VERIFIER_ROLES = frozenset({"verifier", "trusted_verifier", "draft_verifier"})

GATEWAY_TASK = """EXISTS (SELECT 1 FROM task_notes origin WHERE origin.task_id=t.task_id
    AND origin.author_role='host' AND origin.kind='goldbach_created')"""
GATEWAY_PAUSED = """EXISTS (SELECT 1 FROM task_notes pause WHERE pause.task_id=t.task_id
    AND pause.author_role='host' AND pause.kind='goldbach_focus_paused')"""
GATEWAY_ORDER = f"""(EXISTS (SELECT 1 FROM exploration_events origin WHERE origin.work_id=w.work_id
    AND origin.kind='goldbach_issued') OR
    (w.planner_agent='{GATEWAY_AGENT}' AND w.delegated_by!='goldbach-gateway'))"""

_identity: ContextVar[tuple[str, str | None, tuple[str, ...]]] = ContextVar(
    "goldbach_identity", default=("admin", None, ("admin",))
)
_overlay_pins: ContextVar[dict | None] = ContextVar("goldbach_overlay_pins", default=None)
_priority: ContextVar[int] = ContextVar("goldbach_job_priority", default=0)


class InvalidFrozenTemplate(ValueError):
    """Lean or the static guard rejected the frozen source."""


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def clean_peer_text(value: str) -> str:
    return "".join(c for c in value if c in "\n\t" or unicodedata.category(c) not in ("Cc", "Cf"))


def string(value, name, limit=160, *, empty=False):
    if not isinstance(value, str) or (not empty and not value.strip()) or len(value.encode()) > limit:
        raise ValueError(f"invalid {name} (maximum {limit} bytes)")
    return value


def integer(value, name, maximum, minimum=1):
    if type(value) is not int or not minimum <= value <= maximum:
        raise ValueError(f"{name} must be an integer from {minimum} to {maximum}")
    return value


def identifier(value):
    if not isinstance(value, str) or not IDENT.fullmatch(value):
        raise ValueError("expected a unique ASCII node identifier")
    return value


def task_identifier(value):
    if isinstance(value, str) and GOLDBACH_GAP_ID.fullmatch(value):
        return value
    return identifier(value)


def member_identifier(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,31}", value.strip(), re.ASCII):
        raise ValueError("invalid member_id (expected 1 to 32 ASCII letters, digits, dots, underscores or hyphens)")
    return value.strip()


def member_roles(identity):
    roles = identity.get("roles", [identity.get("role")])
    if (
        not isinstance(roles, list)
        or not roles
        or any(role not in {"prover", "planner", "admin", *VERIFIER_ROLES} for role in roles)
    ):
        raise ValueError("invalid member roles")
    roles = frozenset(roles)
    primary = roles - VERIFIER_ROLES
    if len(roles & VERIFIER_ROLES) > 1:
        raise ValueError("conflicting verifier roles")
    if len(primary) > 1:
        raise ValueError("conflicting primary roles")
    role = next(iter(primary or roles))
    if "role" in identity and identity["role"] != role:
        raise ValueError("role must match the primary role")
    return role, roles


def static_token_map(path):
    if not path:
        raw = os.getenv("PROOFMESH_TOKENS")
    else:
        candidate = Path(path)
        with candidate.open("rb") as stream:
            if sys.platform != "win32" and os.fstat(stream.fileno()).st_mode & 0o077:
                raise ValueError(f"token file is group/world accessible; run chmod 600 {candidate}")
            raw = stream.read().decode("utf-8")
    if raw is None:
        return None
    tokens = json.loads(raw)
    if not isinstance(tokens, dict):
        raise ValueError("expected token map")
    return tokens


def atomic_write(path: Path, content: str, *, replace: bool = True) -> None:
    fd, temp = tempfile.mkstemp(dir=path.parent, prefix=".proofmesh-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            if hasattr(os, "fchmod"):
                os.fchmod(out.fileno(), 0o600)
            out.write(content)
        if replace:
            os.replace(temp, path)
        else:
            os.link(temp, path)
    finally:
        Path(temp).unlink(missing_ok=True)


def request_json(args, path: str, data=None):
    if urlsplit(args.url).scheme not in {"http", "https"}:
        raise ValueError("expected an HTTP(S) server URL")
    headers = {"Authorization": "Bearer " + args.token} if args.token else {}
    body = None
    if data is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(data).encode("utf-8")
    request = Request(args.url.rstrip("/") + path, data=body, headers=headers)
    with build_opener(NoRedirect).open(request, timeout=30) as response:
        return json.load(response)


def import_header(imports) -> str:
    return "".join(f"import {name}\n" for name in sorted(set(imports)))


def shared_header(imports, shared_prelude: str) -> str:
    source = import_header(imports)
    if shared_prelude:
        source += f"section\nnamespace ProofMesh.Shared\n{shared_prelude}\nend ProofMesh.Shared\nend\n"
    return source


def proposition_term(statement: str) -> str:
    if "\n" in statement or ":=" in statement:
        return "(\n" + indent(statement, "  ") + "\n)"
    return f"({statement})"


def theorem_signature(name: str, statement: str, children=()) -> str:
    binders = "".join(f" ({c['node_id']} : {proposition_term(c['statement'])})" for c in children)
    target = proposition_term(statement) if "\n" in statement or ":=" in statement else statement
    return f"theorem {name}{binders} : {target}"


def module_names(values) -> list[str]:
    if not isinstance(values, list) or any(
        not isinstance(v, str) or not re.fullmatch(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*", v)
        for v in values
    ):
        raise ValueError("invalid imports")
    return sorted(set(values))


def modules(values, target, allowed_imports=None) -> list[str]:
    values = module_names(values)
    result = check_lean_source(
        import_header(values) + "theorem goal : True := by trivial",
        allowed_imports=set(allowed_imports or ()),
        target_module=target,
    )
    if not result.ok:
        raise ValueError("; ".join(result.errors))
    return values


def proposition(value, allowed_imports=None) -> str:
    value = string(value, "closed proposition", 16 * 1024).strip().replace("\r\n", "\n")
    if any(t in value for t in ("--", "/-", "-/")):
        raise ValueError("comments are forbidden in a closed proposition")
    depth = 0
    for match in re.finditer(r"(?<![\w'])'(?:\\.|[^'\\\n])'|[()]", value):
        token = match.group()
        if token == "(":
            depth += 1
        elif token == ")":
            depth -= 1
            if depth < 0:
                break
    if depth:
        raise ValueError("unbalanced parentheses in closed proposition")
    guard = check_lean_source(
        f"theorem goal : (\n{value}\n) := by trivial",
        allowed_imports=set(allowed_imports or ()),
    )
    if not guard.ok:
        raise ValueError("; ".join(guard.errors))
    return value


def root_template(root, module_name, statement, imports, permitted, shared_prelude=""):
    return dict(
        node_id=root,
        parent_node_id=None,
        module_name=module_name,
        statement=statement,
        imports=imports,
        shared_prelude=shared_prelude,
        allowed_imports=permitted,
        version=1,
        depends_on=[],
        deps=[],
    )


def insert_task(
    conn,
    task_id,
    module_name,
    statement,
    imports,
    backend,
    permitted,
    root,
    children=(),
    glue_proof=None,
    helpers="",
    shared_prelude="",
    owner_planner=None,
    co_planners=(),
    priority=10,
    tags=(),
    dispatch_enabled=True,
    overlay_pins=None,
    trusted_module_versions=None,
):
    conn.execute(
        """INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,
        allowed_imports,shared_prelude,overlay_pins,trusted_module_versions,owner_planner,
        co_planners,priority,tags,dispatch_enabled)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (
            task_id,
            module_name,
            statement,
            json.dumps(imports),
            backend,
            json.dumps(sorted(permitted)),
            shared_prelude,
            json.dumps(overlay_pins or {}),
            json.dumps(trusted_module_versions or {}),
            owner_planner,
            json.dumps(list(co_planners)),
            priority,
            json.dumps(list(tags)),
            int(bool(dispatch_enabled)),
        ),
    )
    conn.execute(
        """INSERT INTO nodes(node_id,task_id,statement,imports,status,glue_proof,glue_helpers)
        VALUES(?,?,?,?,?,?,?)""",
        (root, task_id, statement, json.dumps(imports), "DECOMPOSED" if children else "OPEN", glue_proof, helpers),
    )


def latest_host_blocker(conn, node_id):
    row = conn.execute(
        """SELECT content FROM task_notes WHERE node_id=? AND kind='blocker'
        AND author_member='host' AND authority='authoritative' ORDER BY note_id DESC LIMIT 1""",
        (node_id,),
    ).fetchone()
    return row[0] if row else None


def stop_orders(conn, task_id, operator, end_status, reason):
    now = time.time()
    conn.execute(
        """UPDATE exploration_grants SET handoff_until=LEAST(handoff_until,?) WHERE work_id IN
        (SELECT work_id FROM explorations WHERE task_id=?)""",
        (now + HANDOFF_GRACE_SECONDS, task_id),
    )
    stopped = conn.execute(
        """UPDATE explorations AS w SET status=:end_status
        WHERE w.task_id=:task AND (w.status IN ('OPEN','LEASED','CANDIDATE','BUDGET_EXHAUSTED')
            OR (w.status='FOCUS_PAUSED' AND :end_status='GOLDBACH_PROVED'))
        RETURNING work_id,epoch""",
        dict(task=task_id, end_status=end_status),
    ).fetchall()
    conn.executemany(
        """INSERT INTO exploration_events(work_id,operator,agent,epoch,kind,content,created_at)
        VALUES(?,?,'host',?,'stopped',?,?)""",
        ((row["work_id"], operator, row["epoch"], reason, now) for row in stopped),
    )


def finish_lease(conn, row):
    conn.execute(
        """UPDATE exploration_grants SET handoff_until=LEAST(handoff_until,?)
        WHERE work_id=? AND epoch=?""",
        (time.time() + HANDOFF_GRACE_SECONDS, row["work_id"], row["epoch"]),
    )


def configure_exploration(conn, task_id, enabled, active_limit=None, draft_limit=None):
    if type(enabled) is not bool:
        raise ValueError("exploration_enabled must be boolean")
    prior = conn.execute("SELECT * FROM exploration_settings WHERE task_id=?", (task_id,)).fetchone()
    active = integer(
        active_limit if active_limit is not None else (prior["max_active"] if prior else DEFAULT_ACTIVE_LIMIT),
        "exploration_active_limit",
        100,
    )
    drafts = integer(
        draft_limit if draft_limit is not None else (prior["draft_limit"] if prior else DEFAULT_DRAFT_LIMIT),
        "exploration_draft_limit",
        10000,
        0,
    )
    conn.execute(
        """INSERT INTO exploration_settings(task_id,enabled,max_active,draft_limit)
        VALUES(?,?,?,?) ON CONFLICT(task_id) DO UPDATE SET enabled=excluded.enabled,
        max_active=excluded.max_active,draft_limit=excluded.draft_limit""",
        (task_id, enabled, active, drafts),
    )
    if prior and prior["enabled"] and not enabled:
        stop_orders(conn, task_id, _identity.get()[1] or "admin", "STOPPED", "Exploration disabled by administrator")


configure = configure_exploration


@contextmanager
def authenticated_as(role, member_id, roles=None):
    token = _identity.set((role, member_id, tuple(roles or (role,))))
    try:
        yield
    finally:
        _identity.reset(token)


@contextmanager
def verification_overlays(pins):
    token = _overlay_pins.set(pins)
    try:
        yield
    finally:
        _overlay_pins.reset(token)


@contextmanager
def verification_priority(priority):
    if type(priority) is not int or not 0 <= priority <= 100:
        raise ValueError("priority must be an integer from 0 to 100")
    token = _priority.set(priority)
    try:
        yield
    finally:
        _priority.reset(token)


def _legacy_allowed(conn, member) -> bool:
    row = conn.execute("SELECT legacy_deadline FROM github_policy WHERE singleton=1").fetchone()
    deadline = row[0] if row else None
    return (deadline is None or deadline > time.time()) and not conn.execute(
        "SELECT 1 FROM github_members WHERE LOWER(member_id)=LOWER(?) AND legacy_blocked=1",
        (member,),
    ).fetchone()


class GoldbachSyncRuntime:
    """Minimal DB + local Verifier context for goldbach_sync and import_gap."""

    def __init__(self, db, verifier, *, static_members=None, static_planners=None):
        self.db = db
        self.verifier = verifier
        self.static_members = static_members
        self.static_planners = static_planners
        self._checked_templates: OrderedDict = OrderedDict()

    def _validate_planners(self, conn, members):
        if not members:
            return
        caller = _identity.get()[1]
        static = self.static_members
        if static is None:
            tokens = static_token_map(os.getenv("PROOFMESH_TOKENS_FILE")) or {}
            if tokens or os.getenv("PROOFMESH_TOKEN"):
                static = {identity["member_id"] for identity in tokens.values()}
        if static is None and not conn.execute(
            "SELECT 1 FROM member_tokens UNION ALL SELECT 1 FROM invite_codes UNION ALL SELECT 1 FROM github_policy LIMIT 1"
        ).fetchone():
            if caller is None:
                return
            static = {caller}
        for member in members:
            if conn.execute(
                "SELECT 1 FROM github_members WHERE LOWER(member_id)=LOWER(?) AND roles!='[]'",
                (member,),
            ).fetchone():
                continue
            if not _legacy_allowed(conn, member) or (
                member not in (static or ())
                and not conn.execute(
                    "SELECT 1 FROM member_tokens WHERE member_id=? AND revoked_at IS NULL",
                    (member,),
                ).fetchone()
            ):
                raise ValueError("task planner must be a registered member")

    def _validate_exploration_owner(self, conn, task_id):
        row = conn.execute("SELECT owner_planner FROM tasks WHERE task_id=?", (task_id,)).fetchone()
        if row is None:
            raise KeyError(task_id)
        owner = row["owner_planner"]
        if not owner:
            raise ValueError("an enabled research task requires a named owner_planner")
        planners = self.static_planners
        if planners is None:
            tokens = static_token_map(os.getenv("PROOFMESH_TOKENS_FILE"))
            if tokens:
                planners = {
                    identity["member_id"]
                    for identity in tokens.values()
                    if member_roles(identity)[0] in ("planner", "admin")
                }
        if planners is None and not conn.execute(
            "SELECT 1 FROM member_tokens UNION ALL SELECT 1 FROM invite_codes UNION ALL SELECT 1 FROM github_policy LIMIT 1"
        ).fetchone():
            return
        if conn.execute(
            """SELECT 1 FROM github_members,pm_json_each(roles)
            WHERE LOWER(member_id)=LOWER(?) AND value IN ('planner','admin')""",
            (owner,),
        ).fetchone():
            return
        if not _legacy_allowed(conn, owner) or (
            owner not in (planners or ())
            and not conn.execute(
                """SELECT 1 FROM member_tokens
                WHERE member_id=? AND revoked_at IS NULL AND role IN ('planner','admin')""",
                (owner,),
            ).fetchone()
        ):
            raise ValueError("exploration owner_planner needs an active planner or admin membership")

    @staticmethod
    def _node(conn, node_id):
        row = conn.execute(
            f"""SELECT n.*,t.module_name,t.backend,t.allowed_imports,t.shared_prelude,t.overlay_pins,
                       t.trusted_module_versions,t.priority AS task_priority,t.tags AS task_tags,
                       {GATEWAY_PAUSED} AS focus_paused,t.status AS task_status,t.imports AS task_imports
                FROM nodes n JOIN tasks t USING(task_id) WHERE node_id=?""",
            (node_id,),
        ).fetchone()
        if row is None:
            raise KeyError(node_id)
        node = dict(row)
        node["catalogue_paused"] = CATALOGUE_PAUSE_TAG in json.loads(node.pop("task_tags"))
        node["imports"] = json.loads(node["imports"])
        node["allowed_imports"] = set(json.loads(node["allowed_imports"]))
        node["overlay_pins"] = json.loads(node["overlay_pins"] or "{}")
        node["trusted_module_versions"] = json.loads(node["trusted_module_versions"])
        node["task_imports"] = json.loads(node["task_imports"])
        dependencies = conn.execute(
            """SELECT n.node_id,n.statement,n.imports FROM pm_json_each(?) dep
               JOIN nodes n ON n.node_id=dep.value AND n.task_id=?
               ORDER BY dep.key::int""",
            (node["depends_on"], node["task_id"]),
        )
        node["depends_on"] = json.loads(node["depends_on"])
        node["deps"] = [{**dep, "imports": json.loads(dep["imports"])} for dep in dependencies]
        return node

    def _template_inputs(self, node):
        imports = sorted(set(node["imports"]).union(*(c["imports"] for c in node["deps"])))
        name = "goal" if node["parent_node_id"] else node["module_name"]
        source = shared_header(imports, node["shared_prelude"]) + "section\n"
        if node["parent_node_id"]:
            source += f"namespace ProofMesh.Node_{node['node_id']}\n"
        for dep in node["deps"]:
            source += f"example : Prop := {proposition_term(dep['statement'])}\n"
        sig = theorem_signature(name, node["statement"], node["deps"])
        source += sig + " :=\n  by\n    sorry\n"
        if node["parent_node_id"]:
            source += f"end ProofMesh.Node_{node['node_id']}\n"
        source += "end\n"
        versions = tuple(
            sorted(
                (mod, entry["artifact_path"])
                for mod, entry in node.get("trusted_module_versions", {}).get("modules", {}).items()
            )
        )
        return (
            self.verifier,
            source,
            sig,
            node["module_name"],
            tuple(sorted(node["allowed_imports"])),
            tuple(sorted(node["overlay_pins"].items())),
            versions,
        )

    def _check_template(self, node):
        key = self._template_inputs(node)
        with self.db.lock:
            if key in self._checked_templates:
                self._checked_templates.move_to_end(key)
                return key
        verifier, source, signature, target, allowed, pins, _ = key
        with verification_overlays(dict(pins)):
            result = verifier.verify_template(source, signature, target_module=target, allowed_imports=allowed)
        if not result.ok or (verifier.backend == "lean" and not result.compiler_checked):
            if result.environment_unavailable or result.execution_class == "ENV_FAULT":
                raise ValueError(f"{NO_VERIFIER_CAPACITY}; frozen template {node['node_id']}: " + "; ".join(result.errors))
            if not result.counts_toward_job_outcome:
                raise ValueError(f"frozen template {node['node_id']}: " + "; ".join(result.errors))
            err_cls = InvalidFrozenTemplate if not result.guard_ok or result.compiler_checked else ValueError
            diagnostic = "; ".join(result.errors) or "compiler check required"
            raise err_cls(f"frozen template {node['node_id']}: {diagnostic}")
        with self.db.lock:
            self._checked_templates[key] = None
            if len(self._checked_templates) > 256:
                self._checked_templates.popitem(last=False)
        return key

    def create_task(self, *, task_id, module_name, frozen_statement, imports, shared_prelude=""):
        key = task_identifier(task_id)
        if not isinstance(module_name, str) or not MODULE.fullmatch(module_name):
            raise ValueError("invalid module_name")
        checked_imports = modules(list(imports), module_name, list(imports))
        checked_statement = proposition(frozen_statement, checked_imports)
        root_id = "root_" + uuid.uuid4().hex
        node = root_template(key, module_name, checked_statement, checked_imports, checked_imports, shared_prelude)
        with self.db.transaction(write=False) as conn:
            node["overlay_pins"] = self.verifier.module_pins(conn, checked_imports)
        self._check_template(node)
        with self.db.transaction() as conn:
            insert_task(
                conn,
                key,
                module_name,
                checked_statement,
                checked_imports,
                self.verifier.backend,
                checked_imports,
                root=root_id,
                shared_prelude=shared_prelude,
                overlay_pins=node["overlay_pins"],
            )
        return key
