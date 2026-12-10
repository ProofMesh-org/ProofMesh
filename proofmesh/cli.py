"""Operator commands for a local or HTTP ProofMesh blackboard."""

import argparse
import json
import math
import os
import secrets
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from collections import Counter
from contextlib import closing
from pathlib import Path
from urllib.error import HTTPError
from urllib.parse import quote, urlsplit
from urllib.request import Request

from . import __version__, import_gap, server, toolchain, updater, worker
from .http_transport import build_opener
from .admission import IMAGE, validate_host_url
from .dispatch_trial import analyze_trial
from .dispatch_replay import replay_dispatch
from .attribution import normalize_model_id
from .model_tiers import classify_model, load_tier_overrides, tier_catalog_payload
from .db import NOTE_KINDS, REPLAN_PROPOSAL_STATUSES, ProofMeshDB
from .pg import DBError
from .local_config import (PATH_KEYS, REPO_MARKERS, TOOLKIT_MARKERS, add_local_options, build_lean_env, find_lake_in_dir,
                           is_lean_project, load_verifier_config, resolve_local_paths)
from .invites import VERIFIER_ROLES, string
from .service import ProofMeshService, member_identifier, task_identifier
from .signatures import SignatureIndex, signature_index_ready
from .module_registry import audit_and_publish
from .smoke import run_smoke
from .toolkit_catalog import ToolkitCatalog, annotate_entry, load_task_scope
from .verifier import Verifier
from .verifier_pool import pool_status


def print_json(value):
    print(json.dumps(value, ensure_ascii=False, indent=2))


DOCTOR_DEFAULT_LINES = 10


def _check_status(name, item, required):
    if item["ok"]:
        return "OK"
    return "FAIL" if name in required else "WARN"


def _check_line(name, item, required):
    status = _check_status(name, item, required)
    # The toolchain check carries its source inside the detail line already.
    source = "" if "expected" in item else (f" [{item['source']}]" if "source" in item else "")
    return f"{status:4}  {name:16}{source}  {' '.join(item['detail'].splitlines())}"


def doctor(args):
    config = load_verifier_config(args.config, auto_discover=not args.no_auto_discover)
    # Resolve the expectation before discovery: the same pinned toolchain must
    # rank candidate projects and decide the check, otherwise discovery can pick
    # a project (and a Mathlib cache) the doctor then reports as a mismatch.
    expected_toolchain, expectation_source, expectation_problem = toolchain.expected(config=config)
    paths = resolve_local_paths(args, config, expected_toolchain=expected_toolchain)
    sources = paths["sources"]
    checks = {}

    def check(name, ok, detail, **extra):
        checks[name] = {"ok": bool(ok), "detail": str(detail), **extra}

    expected_version = toolchain.version(expected_toolchain)
    check("python", sys.version_info >= (3, 11), sys.version.split()[0])
    project = paths["lean_project"]
    lean_bin = paths["lean_bin"]
    env = build_lean_env(lean_bin)
    if lean_bin:
        lake = find_lake_in_dir(lean_bin)
    else:
        lake = shutil.which("lake")
        if lake:
            sources["lean_bin"] = "env"
    check("lean_bin", lake, lean_bin or (Path(lake).parent if lake else "not found"))
    check("lake", lake, lake or "not found")
    version = "lake not found"
    compiled = False
    if lake:
        try:
            result = subprocess.run([lake, "env", "lean", "--version"], cwd=project, env=env,
                                    text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30)
            version = result.stdout.strip() or f"exit {result.returncode}"
            compiled = result.returncode == 0
        except (OSError, subprocess.TimeoutExpired) as exc:
            version = str(exc)
    check("lean_version", compiled, version)
    actual_version = toolchain.version_in(version)
    detail = f"expected {expected_toolchain} [{expectation_source}], actual {actual_version or version}"
    if expectation_problem:
        detail = f"{detail}; {expectation_problem}"
    check("lean_toolchain", compiled and actual_version == expected_version, detail,
          expected=expected_toolchain, actual=actual_version or version, source=expectation_source)
    cache = paths["mathlib_cache"]
    check("mathlib_cache", cache, cache or "Mathlib.olean not found")
    check("lean_project", project and is_lean_project(project), project or "not configured")
    docker = shutil.which("docker")
    check("docker", docker, docker or "not found")
    image = args.l2_image or config.get("l2_image") or os.getenv("PROOFMESH_L2_IMAGE")
    if args.l2_image:
        sources["l2_image"] = "cli"
    elif "l2_image" in config:
        sources["l2_image"] = "config"
    else:
        sources["l2_image"] = "env" if image else "none"
    check("l2_image", image, image or "not configured")
    for name, files in (("goldbach_repo", REPO_MARKERS), ("toolkit_dir", TOOLKIT_MARKERS)):
        path = paths[name]
        missing = [f for f in files if not path or not (path / f).is_file()]
        check(name, not missing, ("missing " + ", ".join(missing)) if path and missing else path or "not configured")
    config_paths = {key: str(paths[key]) for key in PATH_KEYS if paths[key] is not None}
    required = {key for key in config_paths if args.write_config or sources[key] in ("cli", "config")}
    required.add("python")
    if "lean_project" in required:
        required.update(("lean_toolchain", "mathlib_cache"))
    for name, source in sources.items():
        if name in checks:
            checks[name]["source"] = source
    ok = all(checks[name]["ok"] for name in required)
    if ok and args.write_config:
        template = {**config_paths, "token_env": "PROOFMESH_TOKEN"}
        if expectation_source == "config":
            # Persist what the doctor accepted, in canonical form. A value that was
            # ignored as a typo (``expectation_problem``) must not be laundered
            # into a freshly written config.
            template[toolchain.CONFIG_KEY] = expected_toolchain
        if image:
            template["l2_image"] = image
        path = args.write_config.expanduser()
        path.parent.mkdir(parents=True, exist_ok=True)
        atomic_write(path, json.dumps(template, indent=2) + "\n", replace=False)
    if args.json:
        print_json({"ok": ok,
                    "expected": {"toolchain": expected_toolchain, "source": expectation_source},
                    "checks": checks})
        return 0 if ok else 1
    if args.verbose:
        for name, item in checks.items():
            print(_check_line(name, item, required))
        return 0 if ok else 1
    # Default output stays short: the expectation, then only what failed.
    print(f"proofmesh doctor  期望工具链 {expected_toolchain} [{expectation_source}]")
    if expectation_problem:
        print(f"WARN  {expectation_problem}")
    failed = [name for name, item in checks.items() if not item["ok"]]
    # Required checks decide the exit code, so they must survive the line budget
    # before optional warnings do.
    failed.sort(key=lambda name: name not in required)
    budget = DOCTOR_DEFAULT_LINES - 2 - (1 if expectation_problem else 0)
    if len(failed) > budget:
        # One line is spent on "there is more", so show one fewer failure.
        shown, hidden = failed[:budget - 1], len(failed) - (budget - 1)
    else:
        shown, hidden = failed, 0
    for name in shown:
        print(_check_line(name, checks[name], required))
    if hidden:
        print(f"…另有 {hidden} 项未通过（--verbose 查看）")
    print(f"{len(checks) - len(failed)} 项通过；--verbose 看全部明细，--json 输出结构化结果")
    return 0 if ok else 1


def atomic_write(path, content, *, replace=True):
    # mkstemp creates a private file. Publish only after writing and closing it.
    fd, temp = tempfile.mkstemp(dir=path.parent, prefix=".proofmesh-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            # os.fchmod is POSIX-only: on Windows the attribute does not exist at all,
            # which made every CLI path raise AttributeError. mkstemp already hands back
            # a 0600 file on POSIX, and Windows has no descriptor-level mode to set, so
            # only tighten where the call exists.
            if hasattr(os, "fchmod"):
                os.fchmod(out.fileno(), 0o600)
            out.write(content)
        if replace:
            os.replace(temp, path)
        else:
            os.link(temp, path)  # Atomic no-clobber, including concurrent invocations.
    finally:
        Path(temp).unlink(missing_ok=True)


def init_tokens(args):
    members = {}
    for role, names in (("planner", args.planner), ("prover", args.provers), ("admin", args.admins),
                        ("verifier", args.verifiers), ("trusted_verifier", args.trusted_verifiers),
                        ("draft_verifier", args.draft_verifiers)):
        if names is None:
            continue
        for name in names.split(","):
            member = member_identifier(name.strip())
            roles = members.setdefault(member, [])
            if roles and (role not in VERIFIER_ROLES or not VERIFIER_ROLES.isdisjoint(roles)):
                raise ValueError("member names must be unique")
            roles.append(role)
    if not members:
        raise ValueError("at least one member is required")
    tokens = {}
    for member, roles in members.items():
        identity = {"member_id": member, "role": roles[0]}
        if len(roles) > 1:
            identity["roles"] = roles
        tokens["pm_" + secrets.token_urlsafe(32)] = identity
    content = json.dumps(tokens, ensure_ascii=False, indent=2)
    try:
        atomic_write(args.out, content + "\n", replace=args.force)
    except FileExistsError:
        raise ValueError(f"{args.out} already exists (use --force to replace it)") from None
    if args.print_secrets:
        print(content)
    else:
        print(args.out)
        for identity in tokens.values():
            print("+".join(identity.get("roles", [identity["role"]])), identity["member_id"])


def request_json(args, path, data=None):
    if urlsplit(args.url).scheme not in {"http", "https"}:
        raise ValueError("expected an HTTP(S) server URL")
    headers = {"Authorization": "Bearer " + args.token} if args.token else {}
    body = None
    if data is not None:
        headers["Content-Type"] = "application/json"
        body = json.dumps(data).encode("utf-8")
    request = Request(args.url.rstrip("/") + path, data=body, headers=headers)
    with build_opener(import_gap.NoRedirect).open(request, timeout=30) as response:
        return json.load(response)


def verifier_check(args):
    """Check Lean source in this machine's verifier environment.

    The verifier image used to be the compiler sandbox, so the command validated
    ``--image`` and ran inside it. A Worker now *is* the image, so there is no
    sibling container to emulate: the check compiles in place against the local
    toolchain. It keeps the L1 sandbox by default -- Lean runs in the same bwrap
    sandbox a Worker would use -- and only skips it with an explicit
    ``--sandbox-external`` (the outer deployment is the sandbox). ``--image`` is
    inert metadata kept for one release.
    """
    if args.image is not None:
        print("proofmesh: deprecation warning: --image is inert metadata; the verifier "
              "image is the deployment environment (removed in the next major release)",
              file=sys.stderr)
    if args.sandbox_external:
        print("proofmesh: --sandbox-external: compiling in place; Lean may run as a host process",
              file=sys.stderr)
    signature = args.signature
    if not args.draft and not (signature or args.target_module):
        raise ValueError("strict checks require --signature or --target-module")
    try:
        verifier = Verifier("lean", unsafe_host_l1=args.sandbox_external,
                            require_l1_sandbox=not args.sandbox_external)
    except ValueError as exc:
        # Name the escape hatch: a host without a usable bwrap/scope is not a
        # silent failure, and the outer-deployment case is an explicit choice.
        hint = "" if "--sandbox-external" in str(exc) else (
            " (install bubblewrap plus a systemd user scope, or pass --sandbox-external "
            "to compile in place as a host process)")
        raise ValueError(f"{exc}{hint}") from exc
    result = verifier.verify(args.source.read_bytes().decode("utf-8"), signature, allow_sorry=args.draft,
                             target_module=args.target_module, audit_target=args.target_module,
                             allowed_imports=args.allow_import)
    print_json(dict(ok=result.ok, compiler_checked=result.compiler_checked, diagnostic=result.diagnostic))
    return int(not result.ok)


def upgrade(args):
    if args.url is None and args.version is None and args.source is None:
        raise ValueError("upgrade requires --url, --version, or --source")
    target = args.version
    if args.url is not None and target is None:
        try:
            metadata = request_json(args, "/api/health")
        except HTTPError as exc:
            exc.close()
            if exc.code != 401:
                raise
            snapshot = request_json(args, "/api/cluster/live")
            metadata = snapshot.get("runtime") if isinstance(snapshot, dict) else None
        target = updater.normalize_version(metadata.get("version") if isinstance(metadata, dict) else None)
    elif target is not None:
        target = updater.normalize_version(target)
    spec = updater.build_upgrade_spec(target, args.source)
    newer = updater.is_newer_version(__version__, target)
    result = dict(ok=True, previous_version=__version__, target_version=target, spec=spec, update_available=newer)
    # A Host can advertise a newer release. Only an explicit local choice may reinstall or downgrade.
    if not args.check and (args.url is None or args.version is not None or newer):
        result.update(updater.perform_upgrade(target, source=args.source))
    if args.json:
        print_json(result)
    else:
        print(f"Current {__version__} | Target {target or spec} | Update available: {newer if target else 'unknown'}")
        if result.get("installed_version"):
            print("Installed", result["installed_version"])
        if result.get("error"):
            print(result["error"], file=sys.stderr)
    return 0 if result["ok"] else 1


def notes(args):
    options = {key: getattr(args, key) for key in ("kind", "node_id", "content", "limit", "since_id")
               if getattr(args, key, None) is not None}
    post = args.action == "post"
    # Listing notes never writes, so it must not bootstrap or migrate either.
    with closing(ProofMeshDB(args.db, must_exist=True, read_only=not post)) as db:
        service = ProofMeshService(db, Verifier("mock"))
        method = service.post_note if post else service.list_notes
        result = method(args.task_id, **options)
    if args.json:
        print_json(result)
    else:
        for note in [result["note"]] if post else result["notes"]:
            print(note["note_id"], note["kind"], note["authority"], note["author_member"],
                  note["node_id"] or "—", note["content"], sep="  ")


def proposals(args):
    listing = args.action == "list"
    data = None
    if not listing:
        pid = args.proposal_id or args.identifier
        if not pid or (args.proposal_id and args.identifier):
            raise ValueError("specify one proposal ID")
        data = dict(decision=args.action, review_note=args.review_note,
                    small_case=args.small_case, counterexample=args.counterexample)
    # Listing is read-only; approving or rejecting a proposal writes its decision.
    with closing(ProofMeshDB(args.db, must_exist=True, read_only=listing)) as db:
        with db.transaction(write=False) as conn:
            task = conn.execute("SELECT backend FROM tasks WHERE task_id=?", (args.task_id,)).fetchone()
            if not task:
                raise ValueError("unknown task")
            if not listing and not conn.execute("SELECT 1 FROM replan_proposals WHERE task_id=? AND proposal_id=?",
                                                (args.task_id, pid)).fetchone():
                raise ValueError("unknown proposal for task")
        if listing:
            verifier = Verifier(task["backend"])
        else:
            external = bool(getattr(args, "sandbox_external", False))
            verifier = Verifier(task["backend"], project_dir=getattr(args, "lean_project", None),
                                l1_sandbox=getattr(args, "l1_sandbox", None),
                                unsafe_host_l1=external, require_l1_sandbox=not external,
                                allow_unsafe_host_env=False)
        service = ProofMeshService(db, verifier)
        result = (service.list_replan_proposals(args.task_id, args.status) if listing
                  else service.review_replan_proposal(pid, **data))
    if args.json:
        print_json(result)
    else:
        for row in result["proposals"] if listing else [result["proposal"]]:
            print(row["proposal_id"], row["status"], row["target_node_id"], row["proposer_member"], row["rationale"])


def planner_watch(args):
    if not math.isfinite(args.interval) or args.interval <= 0:
        raise ValueError("interval must be positive")
    command = args.on_event_cmd
    if command and os.name != "nt":
        command = shlex.split(command)
    previous = set()
    while True:
        current = set()
        event = {"needs_replan_nodes": [], "pending_replan_proposals": []}
        tasks = read_payload(args) if not args.task_id else [{"task_id": args.task_id}]
        for task in tasks:
            if not task.get("needs_replan_nodes", 1) and not task.get("pending_replan_proposals", 1):
                continue
            scoped = argparse.Namespace(**{**vars(args), "task_id": task["task_id"]})
            overview = read_payload(scoped)
            for node in overview["nodes"]:
                if node["status"] != "NEEDS_REPLAN":
                    continue
                notice = dict(task_id=task["task_id"], node_id=node["node_id"])
                if args.changes_only:
                    notice["version"] = node["version"]
                    key = (task["task_id"], node["node_id"], node["version"])
                    current.add(key)
                    if key in previous:
                        continue
                event["needs_replan_nodes"].append(notice)
            for proposal in overview["pending_proposals"]:
                key = (task["task_id"], proposal["proposal_id"])
                if args.changes_only:
                    current.add(key)
                    if key in previous:
                        continue
                event["pending_replan_proposals"].append(
                    {k: proposal[k] for k in ("task_id", "target_node_id", "proposal_id")})
        previous = current
        has_events = any(event.values())
        if has_events or args.once:
            print(json.dumps(event, ensure_ascii=False), flush=True)
        if command and has_events:
            env = {**os.environ, "PROOFMESH_WATCH_EVENT_JSON": json.dumps(event, ensure_ascii=False)}
            subprocess.run(command, env=env, check=False)
        if args.once:
            return 0
        try:
            time.sleep(args.interval)
        except KeyboardInterrupt:
            return 0


def manage_credentials(args):
    invites = args.command == "invite"
    resource = "invites" if invites else "tokens"
    data = None
    if args.action == "create":
        roles = [args.role]
        data = dict(role=args.role, roles=roles, max_uses=args.max_uses, expires_hours=args.expires_hours, note=args.note)
    if args.url:
        path = "/api/admin/" + resource
        if args.action == "revoke":
            path += "/" + quote(args.identifier, safe="") + "/revoke"
            data = {}
        elif args.action in ("trust", "untrust"):
            path += "/" + quote(args.identifier, safe="") + "/trust"
            data = {"trusted": args.action == "trust"}
        result = request_json(args, path, data)
        if args.action == "create":
            invite_path = result.get("url")
            if invite_path is None:  # Hosts predating /join only serve the invitation form on /live.
                invite_path = "/live#invite?code=" + quote(result["code"], safe="") + "&scope=" + quote(args.role, safe="")
            result["url"] = args.url.rstrip("/") + invite_path
    else:
        # Listing credentials reads only; creating, revoking or trusting writes them.
        listing = args.action == "list"
        with closing(ProofMeshDB(args.db, must_exist=listing, read_only=listing)) as db:
            service = ProofMeshService(db, Verifier("mock"))
            if args.action == "create":
                result = service.create_invite(**data)
            elif args.action == "list":
                result = service.list_invites() if invites else service.list_member_tokens()
            elif args.action in ("trust", "untrust"):
                result = service.set_member_token_trusted(args.identifier, args.action == "trust")
            elif invites:
                result = service.revoke_invite(args.identifier)
            else:
                result = service.revoke_member_token(args.identifier)
    if args.json:
        print_json(result)
    elif args.action == "create":
        print(result["invite_id"], result["code"])
        if args.url:
            print(result["url"])
    else:
        for item in result if isinstance(result, list) else [result]:
            if invites:
                print(item["invite_id"], item["code_hint"], "+".join(item["roles"]),
                      f"{item['uses_count']}/{item['max_uses']}", "active" if item["active"] else "inactive")
            else:
                print(item["token_id"] or "static", item["member_id"] or "—", "+".join(item["roles"]),
                      item["token_hint"], "active" if item["active"] else "revoked")


def read_payload(args, resource=""):
    """Read the board for one reporting command.

    Every caller only reports, so the database is opened read-only: a maintenance
    command must never create schema objects or apply migrations as a side effect.
    """
    task = getattr(args, "task_id", None)
    if not resource and task is not None and getattr(args, "ready_only", False):
        raise ValueError("--ready-only applies only to the task catalogue; omit task_id")
    import_signature_index = getattr(args, "import_signature_index", None)
    with closing(ProofMeshDB(args.db, must_exist=True, read_only=True)) as db:
        if resource == "verifiers":
            with db.transaction(write=False) as conn:
                host = conn.execute("SELECT mode,backend,worker_stale_seconds FROM verifier_host").fetchone()
            if host:
                return pool_status(db, *host)
            return ProofMeshService(db, Verifier("mock")).get_cluster_verifiers()
        if resource == "dispatch-queue":
            with db.transaction(write=False) as conn:
                backends = [row[0] for row in conn.execute(
                    "SELECT DISTINCT backend FROM tasks WHERE status='ACTIVE' AND dispatch_enabled=1")]
                host = conn.execute("SELECT backend FROM verifier_host").fetchone()
            # A board with no dispatchable task, or with mixed backends, has no single
            # verifier backend. Prefer the recorded Host backend so this read-only queue
            # preview keeps filtering by it; never leave the backend unset, because an
            # unset backend used to resolve to mock and would now refuse to start.
            backend = backends[0] if len(backends) == 1 else (host[0] if host else "mock")
            service = ProofMeshService(db, Verifier(backend), import_signature_index=import_signature_index)
            return service.get_dispatch_queue(
                model_id=args.model_id, limit=args.limit, ready_only=getattr(args, "ready_only", False))
        service = ProofMeshService(db, Verifier("mock"), enable_metacognition=resource == "metacognition",
                                   import_signature_index=import_signature_index)
        if resource == "metacognition":
            return service.get_metacognition_report(task, detail=getattr(args, "detail", "full"))
        if resource == "reflect":
            return service.reflect_route(task, node_id=getattr(args, "node_id", None),
                                         max_findings=getattr(args, "max_findings", 3),
                                         has_human_lead=getattr(args, "has_human_lead", None))
        if resource == "live":
            return service.get_cluster_live()
        if resource == "leaderboard":
            return service.get_leaderboard()
        if task is None:
            return service.list_tasks(ready_only=getattr(args, "ready_only", False))
        method = {"": service.get_task_overview, "merged": service.get_merged_proof,
                  "credits": service.get_task_credits, "metacognition": service.get_metacognition_report,
                  "red-team": service.run_red_team_audit}
        return method[resource](task)


def status(args):
    data = read_payload(args)
    if args.task_id is None:
        if args.json:
            print_json(data)
        else:
            for task in data:
                fields = [task["task_id"], task["module_name"], task["status"], task["backend"]]
                if "priority" in task:
                    fields.extend([f"owner={task['owner_planner'] or '—'}", f"priority={task['priority']}",
                                   f"open={task['open_nodes']}", f"leased={task['leased_nodes']}"])
                if "paused_count" in task:
                    fields.append(f"paused_count={task['paused_count']}")
                print(*fields, sep="  ")
            if not data:
                print("No tasks")
        return
    counts = Counter(node["status"] for node in data["nodes"])
    now = time.time()
    leases, alerts, deps = [], [], {}
    for node in data["nodes"]:
        key = node["node_id"]
        if node["status"] == "LEASED" and node["lease_expires_at"] > now:
            leases.append(dict(node_id=key, holder=node["claimed_by"],
                               remaining_seconds=math.ceil(node["lease_expires_at"] - now)))
        if node["status"] == "NEEDS_REPLAN":
            alerts.append(key)
        if node["depends_on"]:
            deps[key] = node["depends_on"]
    states = ("OPEN", "LEASED", "DECOMPOSED", "VERIFIED", "NEEDS_REPLAN", "PRUNED")
    counts = {state: counts[state] for state in states}
    pause = {"paused_count": data["paused_count"]} if "paused_count" in data else {}
    if args.json:
        print_json({**pause, "task_id": data["task_id"], "module_name": data["module_name"], "status": data["status"],
                    "backend": data["backend"], "merge_error": data["merge_error"], "node_counts": counts,
                    "active_leases": leases, "needs_replan": alerts, "depends_on": deps})
        return
    print(f"{data['task_id']}  {data['module_name']}  {data['backend']}  {data['status']}")
    if data["merge_error"]:
        print(data["merge_error"])
    print("  ".join(f"{key}={value}" for key, value in (counts | pause).items()))
    for lease in leases:
        print("lease {node_id}  {holder}  {remaining_seconds}s".format(**lease))
    for key in alerts:
        print("NEEDS_REPLAN", key)
    for key, nodes in deps.items():
        print(key, "depends_on", ", ".join(nodes))


def export_merged(args):
    merged = read_payload(args, "merged")
    source = merged["merged_source"]
    if not source:
        raise ValueError(merged["merge_error"] or f"{args.task_id} has no merged proof ({merged['status']})")
    if args.check_axioms:
        verifier = Verifier("lean", project_dir=args.lean_project, l1_sandbox=args.l1_sandbox,
                            unsafe_host_l1=args.sandbox_external,
                            require_l1_sandbox=not args.sandbox_external, allow_unsafe_host_env=False)
        print(f"L1 sandbox: {verifier.active_sandbox}", file=sys.stderr)
        result = verifier.check_axioms(source, merged["module_name"], allowed_imports=merged["allowed_imports"])
        if not result.ok:
            raise ValueError("axiom check failed: " + result.lean_error_digest)
    if args.out:
        atomic_write(args.out, source)
    else:
        sys.stdout.write(source)


def credits(args):
    data = read_payload(args, "credits")
    if args.json:
        print_json(data)
    else:
        print(data["attribution_markdown"])


def leaderboard(args):
    data = read_payload(args, "leaderboard")
    if args.json:
        print_json(data)
    else:
        print(data["leaderboard_markdown"])


def live(args):
    data = read_payload(args, "live")
    if args.json:
        print_json(data)
        return
    online, runtime, outcomes = data["online"], data["runtime"], data["outcomes"]
    pool = online["verifiers"]
    print(f"ProofMesh Live ({pool['verifier_mode']}, {pool['backend']})  uptime {runtime['uptime_seconds']}s")
    print(f"Online: {online['planners']['count']} planners, {online['provers']['count']} provers, "
          f"{pool['online_workers']} verifiers ({pool['busy_slots']}/{pool['total_slots']} slots)")
    print(f"Active: {runtime['total_active_minutes']} min  Compile: {runtime['total_compile_seconds']}s  "
          f"Pass: {runtime['verify_pass_rate_pct']}% of {runtime['verify_runs_total']} runs")
    print(f"Merged: {outcomes['tasks_merged']}/{outcomes['tasks_total']}  Verified leaves: {outcomes['verified_leaves']}")
    print(f"Tokens [SELF-REPORTED]: {data['tokens']['self_reported_total']}")
    for alert in data["alerts"]:
        print(alert["code"], alert["message"])


def tiers(args):
    models = [normalize_model_id(model) for model in args.models]
    overrides = load_tier_overrides(args.model_tiers_file or os.getenv("PROOFMESH_MODEL_TIERS_FILE"))
    result = [classify_model(model, overrides) for model in models] if models else tier_catalog_payload(overrides)
    if args.json:
        print_json(result)
    elif models:
        for item in result:
            print(f"[{item['tier']}] {item['canonical_model']} ({item['label']}, {item['matched_by']})")
    else:
        print(" · ".join(result["sources"]))
        for tier, group in result["tiers"].items():
            print(f"[{tier}] {group['label']} — {group['description']}")
            if group["models"]:
                print("    " + ", ".join(group["models"]))


def dispatch_queue(args):
    data = read_payload(args, "dispatch-queue")
    if args.json:
        print_json(data)
        return
    print(f"Dispatch queue ({data['backend']})")
    if "paused_count" in data:
        print(f"paused_count={data['paused_count']}")
    for rank, node in enumerate(data["queue"], 1):
        print(rank, node["task_id"], node["node_id"], f"priority={node['priority']}",
              f"load={node['fair_share_load']:.3f}", sep="  ")
    if not data["queue"]:
        print("No claimable open nodes")


def dispatch_capture(args):
    validate_host_url(args.url, secure_for="dispatch pilot capture")
    sessions = json.loads(args.sessions.read_text(encoding="utf-8"))
    print_json(request_json(args, "/api/admin/dispatch/capture",
                            dict(task_id=args.task_id, role=args.role, sessions=sessions)))


def dispatch_replay(args):
    if args.capture:
        from .dispatch_pilot import replay
        captures = [json.loads(path.read_text(encoding="utf-8")) for path in args.capture]
        print_json(replay(captures, args.task_id, args.budget))
        return
    snapshot = json.loads(args.snapshot.read_text(encoding="utf-8"))
    result = replay_dispatch(snapshot, args.task_id, args.budget)
    print_json(result)


def search_toolkit(args):
    options = dict(task_id=args.task_id, kind=args.kind, stage=args.stage,
                   only_importable=args.only_importable, limit=args.limit, offset=args.offset)
    catalog = ToolkitCatalog(args.toolkit_catalog)
    if not catalog.available:
        result = catalog.unavailable(args.task_id)
    else:
        task_id = None if args.task_id is None else task_identifier(string(args.task_id, "task_id", 512))
        signatures = SignatureIndex(args.import_signature_index)
        with closing(ProofMeshDB(args.db, read_only=True)) as db:
            with db.transaction(write=False) as conn:
                task = load_task_scope(conn, task_id)
                result = catalog.search(
                    args.query, task_id=task_id, kind=args.kind, stage=args.stage,
                    only_importable=args.only_importable, limit=args.limit, offset=args.offset,
                    annotate=lambda entry: annotate_entry(
                        entry, task, signature_index_ready=lambda module: signature_index_ready(signatures, module)),
                )
    if args.json:
        print_json(result)
    elif not result["available"]:
        print(result["hint"])
    else:
        for entry in result["entries"]:
            details = entry.get("import") or entry.get("category") or entry.get("source_kind", "reference")
            mode = entry.get("reuse_mode", "reference")
            print(entry["id"], entry["kind"], details, mode, entry["summary"], sep="  ")
    return 0


def dispatch_trial(args):
    records = json.loads(args.records.read_text(encoding="utf-8"))
    captures = [json.loads(path.read_text(encoding="utf-8")) for path in args.capture]
    print_json(analyze_trial(records, captures))


def red_team(args):
    report = read_payload(args, "red-team")
    if args.json:
        print_json(report)
        return
    summary = report["summary"]
    print(f"Red team {report['task_id']}: {summary['findings']} findings · {summary['highest_severity']}")
    for finding in report["findings"]:
        node = f"[{finding['node_id']}] " if finding.get("node_id") else ""
        print(f"  {finding['severity'].upper():4} {finding['code']}: {node}{finding['detail']}")
        if finding.get("suggested_action"):
            print(f"       -> {finding['suggested_action']}")


def metacognition(args):
    report = read_payload(args, "metacognition")
    if report.get("enabled") is False:
        message = f"metacognition is disabled on this Host: {report.get('error', '')}"
        if args.json:
            print_json(report)
        else:
            print(message, file=sys.stderr)
        return 0
    if not report.get("available", True):
        message = f"metacognition unavailable for {report['task_id']}: {report.get('error', 'unknown error')}"
        if args.json:
            print_json(report)
        else:
            print(message, file=sys.stderr)
        return 0
    if args.json:
        print_json(report)
        return
    summary = report["summary"]
    print(f"Metacognition {report['task_id']}: {summary['active']} active · {summary['open']} open · "
          f"{summary['leased']} leased · {summary['closed']} closed · [meta] {summary['meta_coverage']:.0%} · "
          f"pending {summary['pending_proposals']} · {summary['highest_severity']}")
    for signal in report["global_signals"]:
        print(f"  {signal['severity'].upper():5} {signal['code']}: {signal['detail']}")
    for node in report["nodes"]:
        for signal in node["signals"]:
            print(f"  {signal['severity'].upper():5} {node['node_id']}: {signal['code']}: {signal['detail']}")
    if report["recommended_actions"]:
        print("Next actions:")
        for action in report["recommended_actions"]:
            nodes = " [" + ", ".join(action["nodes"]) + "]" if action["nodes"] else ""
            print(f"  - {action['action']}{nodes}")
    else:
        print("No metacognitive signals")


def reflect(args):
    report = read_payload(args, "reflect")
    if not report.get("available", True):
        message = f"reflector unavailable for {report['task_id']}: {report.get('error', 'unknown error')}"
        if args.json:
            print_json(report)
        else:
            print(message, file=sys.stderr)
        return 0
    if args.json:
        print_json(report)
        return
    feas = report["feasibility"]
    target = f"{report['task_id']}/{report['node_id']}" if report.get("node_id") else report["task_id"]
    dec = report.get("route_decision") or {}
    rlevel = report.get("risk_level", "low")
    auth = dec.get("decision_authority", "unknown")
    sw = dec.get("switch_scope", "none")
    print(f"Reflect {target}: feasibility={feas['level']} ({feas['score']}/100, confidence={feas['confidence']}) "
          f"· risk={rlevel} · switch={sw} ({auth}) · action={report['recommended_action']}")
    pre = report.get("pre_assessment")
    if pre and pre.get("summary"):
        print(f"  Pre-assessment [{pre.get('readiness')}]: {pre['summary']}")
    pf = report.get("prover_feedback")
    if pf and pf.get("observation_summary"):
        print(f"  Prover feedback: {pf['observation_summary']}")
    for risk in report["risks"]:
        print(f"  {risk['severity'].upper():5} [{risk['category']}] {risk['node_id']} {risk['code']}: {risk['claim']}")
        print(f"        check: {risk['minimal_check']}")
    if report.get("hotspots"):
        print("Hotspots:")
        for spot in report["hotspots"]:
            print(f"  - {spot['node_id']} (v{spot['version']}, {spot['status']}): "
                  f"{spot['feasibility_level']} ({spot['feasibility_score']}/100) -> {spot['recommended_action']}")
    if report["recommendations"]:
        print("Recommendations:")
        for rec in report["recommendations"]:
            preserve = f" [preserve: {', '.join(rec['preserve_verified_nodes'])}]" if rec.get("preserve_verified_nodes") else ""
            print(f"  - [{rec['priority']}] {rec['action']}: {rec['rationale']}{preserve}")


def verifiers(args):
    data = read_payload(args, "verifiers")
    if args.json:
        print_json(data)
        return
    print(f"Verifier pool ({data['verifier_mode']}, {data['backend']}), online: {data['online_workers']}")
    print("  ".join(f"{name}={count}" for name, count in data["jobs"].items()))
    for w in data["workers"]:
        print(w["worker_id"], w["status"], w["backend"], f"{w['active_jobs']}/{w['max_concurrency']} slots",
              "trusted" if w["trusted"] else "draft-only", f"completed={w['jobs_completed']}", f"failed={w['jobs_failed']}", sep="  ")


def smoke_test(args):
    start = time.monotonic()
    backend = "mock" if args.dev_mock else "lean"
    if backend == "lean" and shutil.which("lake") is None:
        # Fail with something an operator can act on. Letting the call raise instead
        # surfaces as "[WinError 2] The system cannot find the file specified" on
        # Windows, which does not name the missing toolchain.
        print(f"FAIL {backend} {time.monotonic() - start:.2f}s  lake is not on PATH")
        return 1
    try:
        run_smoke(backend, args.lean_project, database_url=args.database_url)
    except Exception as exc:
        print(f"FAIL {backend} {time.monotonic() - start:.2f}s  {' '.join(str(exc).split())}")
        return 1
    print(f"PASS {backend} {time.monotonic() - start:.2f}s")
    return 0


def audit_module_command(args):
    """Run the operator-only trusted module admission pipeline."""
    result = audit_and_publish(args.module, project=args.project, baseline_id=args.baseline_id,
                               profile=args.profile, registry=args.registry,
                               artifact_dir=args.artifact_dir, lake=args.lake)
    if args.json:
        print_json(result)
    else:
        print(f"audited {result['module']} ({result['profile']})")
        print(f"artifact: {result['artifact']}")
        print(f"build_sha256: {result['build_sha256']}")
        print(f"signature_index_sha256: {result['signature_index_sha256']}")
    return 0


def main(argv=None):
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "verifier-worker":
        return worker.main(argv[1:])
    if argv and argv[0] == "serve":
        return server.main(argv[1:])
    if argv and argv[0] == "goldbach-gateway":
        from .goldbach_gateway import main as gateway_main
        return gateway_main(argv[1:])
    if argv and argv[0] == "import-gap":
        return import_gap.main(argv[1:])
    if argv and argv[0] == "benchmark":
        from . import benchmark
        return benchmark.main(argv[1:])
    parser = argparse.ArgumentParser(prog="proofmesh", description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("verifier-worker", help="run an outbound verifier worker")
    commands.add_parser("serve", help="start the HTTP and MCP server")
    commands.add_parser("goldbach-gateway", help="sync the public catalogue or run the private submission gateway")
    commands.add_parser("import-gap", help="import a Goldbach lease")
    from .host_drain import set_maintenance
    p = commands.add_parser("maintenance", help="toggle or inspect emergency maintenance for a Host")
    p.add_argument("state", choices=("on", "off", "status"))
    p.add_argument("--database-url", "--db", dest="db",
                   default=os.getenv("PROOFMESH_DATABASE_URL") or os.getenv("DATABASE_URL"),
                   help="Host PostgreSQL connection URL")
    p.add_argument("--db-schema", default=os.getenv("PROOFMESH_DB_SCHEMA"),
                   help="PostgreSQL schema name (optional)")
    p.set_defaults(run=set_maintenance)
    p = commands.add_parser("dispatch-capture", help="capture available sessions and task work for offline replay")
    p.add_argument("--task-id", required=True)
    p.add_argument("--role", required=True, choices=("planner", "researcher", "prover", "verifier", "certificate"))
    p.add_argument("--sessions", required=True, type=Path, help="JSON array of available sessions in pull order")
    p.add_argument("--url", required=True)
    p.add_argument("--token", default=os.getenv("PROOFMESH_TOKEN"))
    p.set_defaults(run=dispatch_capture)
    p = commands.add_parser("dispatch-replay", help="compare task dispatch on saved queues or pilot captures")
    source = p.add_mutually_exclusive_group(required=True)
    source.add_argument("--snapshot", type=Path, help="JSON from dispatch-queue --json")
    source.add_argument("--capture", type=Path, action="append", help="repeat in capture time order")
    p.add_argument("--task-id", required=True)
    p.add_argument("--budget", type=int, default=1, help="number of initial selections to compare")
    p.set_defaults(run=dispatch_replay)
    p = commands.add_parser("dispatch-trial", help="validate and summarize a paired dispatch field trial")
    p.add_argument("--records", type=Path, required=True,
                   help="JSON proofmesh-dispatch-field-trial-v1 record")
    p.add_argument("--capture", type=Path, action="append", default=[],
                   help="repeat for every dispatch-capture file referenced by the trial")
    p.set_defaults(run=dispatch_trial)
    p = commands.add_parser(
        "verifier-check",
        help="check Lean source in this machine's verifier environment",
        description="Check Lean source in this machine's verifier environment. The check compiles "
                    "in place against the local Lean project with the same L1 sandbox a Worker uses; "
                    "without a working bwrap it refuses to run until --sandbox-external is passed.")
    p.add_argument("source", type=Path)
    p.add_argument("--image", help="deprecated: inert metadata kept for one release")
    p.add_argument("--sandbox-external", action="store_true",
                   help="compile in this machine in place; Lean may run as a host process because "
                        "the outer deployment is the sandbox (L1 bwrap is used otherwise)")
    p.add_argument("--draft", action="store_true")
    p.add_argument("--signature")
    p.add_argument("--target-module")
    p.add_argument("--allow-import", action="append", default=[])
    p.set_defaults(run=verifier_check)
    commands.add_parser("benchmark", help="run local formalization benchmarks")
    p = commands.add_parser("upgrade", help="check or install a trusted ProofMesh release")
    p.add_argument("--url", help="Host base URL for version discovery")
    p.add_argument("--token", default=os.getenv("PROOFMESH_TOKEN"))
    p.add_argument("--version", help="explicit release version")
    p.add_argument("--source", help="trusted local directory or HTTPS git repository")
    p.add_argument("--check", action="store_true")
    p.add_argument("--json", action="store_true")
    p.set_defaults(run=upgrade)
    p = commands.add_parser("tiers", help="inspect the math capability rubric or classify models")
    p.add_argument("models", nargs="*")
    p.add_argument("--model-tiers-file", type=Path)
    p.add_argument("--json", action="store_true")
    p.set_defaults(run=tiers)
    p = commands.add_parser("search-toolkit", help="search the optional offline toolkit and route-barrier catalogue")
    p.add_argument("query")
    p.add_argument("--task-id")
    p.add_argument("--kind", choices=("kit", "barrier"))
    p.add_argument("--stage")
    p.add_argument("--only-importable", action="store_true")
    p.add_argument("--limit", type=int, default=5)
    p.add_argument("--offset", type=int, default=0)
    p.add_argument("--database-url", "--db", dest="db", required=True, help="PostgreSQL connection URL")
    p.add_argument("--toolkit-catalog", type=Path, default=os.getenv("PROOFMESH_TOOLKIT_CATALOG"))
    p.add_argument("--import-signature-index", default=os.getenv("PROOFMESH_IMPORT_SIGNATURE_INDEX"))
    p.add_argument("--json", action="store_true")
    p.set_defaults(run=search_toolkit)
    p = commands.add_parser("doctor", help="inspect the verifier environment")
    add_local_options(p)
    p.add_argument("--write-config", type=Path)
    p.add_argument("--verbose", action="store_true", help="print every check instead of only failures")
    p.add_argument("--json", action="store_true")
    p.set_defaults(run=doctor)
    p = commands.add_parser("init-tokens", help="generate private member credentials")
    p.add_argument("--planner")
    p.add_argument("--provers")
    p.add_argument("--admins")
    p.add_argument("--verifiers", help="legacy static trusted verifiers")
    p.add_argument("--trusted-verifiers", help="static shared-pool verifiers")
    p.add_argument("--draft-verifiers", help="static own-draft verifiers")
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--force", action="store_true")
    p.add_argument("--print-secrets", action="store_true")
    p.set_defaults(run=init_tokens)
    for group, actions in (("invite", ("create", "list", "revoke")), ("tokens", ("list", "revoke", "trust", "untrust")),
                           ("notes", ("list", "post")), ("proposals", ("list", "approve", "reject"))):
        operations = commands.add_parser(group).add_subparsers(dest="action", required=True)
        for action in actions:
            p = operations.add_parser(action)
            if group in ("invite", "tokens"):
                source = p.add_mutually_exclusive_group(required=True)
                source.add_argument("--database-url", "--db", dest="db", help="PostgreSQL connection URL")
                source.add_argument("--url")
                p.add_argument("--token", default=os.getenv("PROOFMESH_TOKEN"))
            else:
                p.add_argument("--database-url", "--db", dest="db", required=True, help="PostgreSQL connection URL")
            p.add_argument("--json", action="store_true")
            if group == "proposals":
                p.add_argument("--task-id", required=True)
                if action == "list":
                    p.add_argument("--status", choices=REPLAN_PROPOSAL_STATUSES)
                else:
                    p.add_argument("identifier", nargs="?")
                    p.add_argument("--proposal-id")
                    p.add_argument("--review-note", default="", help="reason for accepting or rejecting the evidence")
                    p.add_argument("--small-case", default="", help="independent check of newly proposed statements")
                    p.add_argument("--counterexample", default="", help="counterexample supporting rejection")
                    p.add_argument("--lean-project", type=Path)
                    p.add_argument("--l1-sandbox", choices=("auto", "docker", "bwrap", "none"))
                    p.add_argument("--sandbox-external", action="store_true")
                p.set_defaults(run=proposals)
                continue
            if group == "notes":
                p.add_argument("--task-id", required=True)
                p.add_argument("--kind", choices=NOTE_KINDS)
                p.add_argument("--node-id")
                if action == "post":
                    p.add_argument("--content", required=True)
                else:
                    p.add_argument("--limit", type=int)
                    p.add_argument("--since-id", type=int)
                p.set_defaults(run=notes)
                continue
            if action == "create":
                p.add_argument("--role", choices=("prover", "planner"), default="prover")
                p.add_argument("--max-uses", type=int, default=1)
                p.add_argument("--expires-hours", type=float, default=48)
                p.add_argument("--note", default="")
            elif action in ("revoke", "trust", "untrust"):
                p.add_argument("identifier", metavar="invite_id" if group == "invite" else "token_id")
            p.set_defaults(run=manage_credentials)
    for command, handler in (("status", status), ("export-merged", export_merged),
                             ("credits", credits), ("leaderboard", leaderboard), ("verifiers", verifiers),
                             ("dispatch-queue", dispatch_queue), ("live", live), ("planner-watch", planner_watch),
                              ("metacognition", metacognition), ("reflect", reflect),
                              ("red-team", red_team)):
        p = commands.add_parser(command)
        if command == "planner-watch":
            p.add_argument("--task-id")
            p.add_argument("--interval", type=float, default=15)
            p.add_argument("--once", action="store_true")
            p.add_argument("--changes-only", action="store_true",
                           help="report newly blocked node versions and newly pending proposals on each poll")
            p.add_argument("--on-event-cmd", help="executable and arguments; event JSON is passed in the environment")
        elif command == "status":
            p.add_argument("task_id", nargs="?")
            p.add_argument("--ready-only", action="store_true",
                           help="show only tasks whose imports, signature index, and dependencies are ready")
        elif command == "dispatch-queue":
            p.add_argument("--model-id", default="unknown", help="preview dispatch for this model")
            p.add_argument("--limit", type=int, default=50, help="number of eligible nodes to capture")
            p.add_argument("--ready-only", action="store_true",
                           help="show only candidates whose imports, signature index, and dependencies are ready")
        elif command not in ("leaderboard", "verifiers", "live"):
            p.add_argument("task_id", nargs="?" if command == "status" else None)
        if command in ("status", "dispatch-queue"):
            p.add_argument("--import-signature-index", type=Path,
                           default=os.getenv("PROOFMESH_IMPORT_SIGNATURE_INDEX") or None,
                           help="signature index for --db (default: PROOFMESH_IMPORT_SIGNATURE_INDEX)")
        p.add_argument("--database-url", "--db", dest="db", required=True, help="PostgreSQL connection URL")
        if command == "export-merged":
            p.add_argument("--out", type=Path)
            p.add_argument("--check-axioms", action="store_true")
            p.add_argument("--l1-sandbox", choices=("auto", "docker", "bwrap", "none"))
            p.add_argument("--sandbox-external", action="store_true")
            p.add_argument("--lean-project", type=Path)
        else:
            p.add_argument("--json", action="store_true")
        if command == "metacognition":
            p.add_argument("--detail", choices=("summary", "full"), default="full",
                           help="summary returns the aggregate view, full adds per-node evidence")
        if command == "reflect":
            p.add_argument("--node-id", help="optional target node ID; omit for task-wide route reflection")
            p.add_argument("--max-findings", type=int, default=3,
                           help="maximum number of prioritized risk items to return (1-10)")
            lead_group = p.add_mutually_exclusive_group()
            lead_group.add_argument("--human-lead", dest="has_human_lead", action="store_true", default=None,
                                    help="explicitly mark a human lead as route-switch decision authority")
            lead_group.add_argument("--autonomous", dest="has_human_lead", action="store_false",
                                    help="explicitly mark autonomous planner agent as route-switch decision authority")
        p.set_defaults(run=handler)
    p = commands.add_parser("smoke-test", help="exercise MCP, verification and merge on a temporary server")
    p.add_argument("--dev-mock", action="store_true",
                   help="run the mock verifier backend instead of Lean (development and CI only)")
    p.add_argument("--lean-project", type=Path)
    p.add_argument("--database-url", "--db", dest="database_url",
                   default=os.getenv("PROOFMESH_DATABASE_URL") or os.getenv("DATABASE_URL"),
                   help="PostgreSQL connection URL (or PROOFMESH_DATABASE_URL / DATABASE_URL)")
    p.set_defaults(run=smoke_test)
    p = commands.add_parser("audit-module", help="audit and atomically admit a trusted Lean module (operator only)")
    p.add_argument("module", help="dotted Lean module name")
    p.add_argument("--project", type=Path, required=True)
    p.add_argument("--baseline-id", required=True)
    p.add_argument("--profile", choices=("basic", "heavy"), default="basic")
    p.add_argument("--registry", type=Path, required=True)
    p.add_argument("--artifact-dir", type=Path, required=True)
    p.add_argument("--lake", default="lake")
    p.add_argument("--json", action="store_true")
    p.set_defaults(run=audit_module_command)
    args = parser.parse_args(argv)
    try:
        return args.run(args) or 0
    except (OSError, ValueError, KeyError, DBError) as exc:
        print(f"proofmesh: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
