"""Shared stateless JSON-RPC dispatcher for HTTP and stdio."""

import hashlib
import inspect
import json
import sqlite3
from functools import lru_cache

from . import __version__
from .attribution import canonical_member
from .db import FAILURE_CLASSES, NOTE_KINDS, touch_presence
from .model_tiers import MODEL_TIERS, NODE_DIFFICULTIES
from .service import ProofMeshService, authenticated_as

PROVER_TOOLS = {
    "propose_replan": "Submit checked replacement glue with 1–8 retained and new children for planner review.",
    "list_replan_proposals": "List a task's replan proposals, optionally filtered by review status.",
    "get_model_tiers": "Read the Host math-capability catalog and optionally classify a model_id.",
    "post_note": "Share a task-wide mathematical hint, blocker or question. Planners and admins can broadcast guidance.",
    "list_notes": "Read chronological task notes, optionally filtered by kind, node and exclusive note ID cursor.",
    "list_failure_history": "Read retained task-scoped failure evidence across nodes and versions; reference only, never a vote.",
    "list_open_nodes": "List claimable nodes in a task.",
    "claim_next_node": "Lease the highest ranked open node across eligible tasks.",
    "claim_node": "Lease an open node and fetch its standalone template, failure history and checkpoint.",
    "verify_draft": "Check a proof term against the frozen signature and renew the lease. Drafts may use sorry.",
    "submit_proof": "Strictly check a complete proof term and commit a leaf.",
    "submit_skeleton": "Check a leased node’s skeleton and dispatch 1–8 named, closed have-holes (no free local variables) as async child nodes. Best for medium-granularity sub-lemmas (avoid splitting trivial 1–2 line tactics); set keep_hole to retain one hard hole immediately while chore holes run asynchronously.",
    "submit_refinement": "Commit 2–4 closed child propositions and a proof term using their node IDs as hypotheses.",
    "save_checkpoint": "Save a partial proof and handoff note. For release=true, send lease_epoch and submission_id for safe retries.",
    "report_failure": "Record a bounded failure report and release the lease.",
    "renew_lease": "Renew the rolling lease without spending a draft attempt. Until verification starts or a nonempty checkpoint is saved, the initial deadline still applies.",
}
PLANNER_TOOLS = {
    "get_metacognition_report": "Read the deterministic metacognition monitor for a task: planner predictions, same-class repeats, cross-family impasses, stale leases, replan churn and suggested actions.",
    "review_replan_proposal": "Approve and apply a pending proposal, or reject it with a review note.",
    "set_node_routing": "Set difficulty, minimum and preferred model tier. Omitted fields are preserved.",
    "get_cluster_verifiers": "Inspect verifier workers, capacity and verification jobs.",
    "get_dispatch_queue": "Inspect the host dispatch ranking for a model family and tags.",
    "update_task_policy": "Update task ownership, collaboration and dispatch settings.",
    "get_task_overview": "Inspect the proof DAG, leases, authoritative guidance and current failure history.",
    "create_task": "Create a frozen theorem, optionally with 1–8 children and checked glue.",
    "replan_node": "Retain active direct children with keep_children, or replace a subtree with an open node, 1–8 children and glue, or a strictly checked proof.",
    "force_release_node": "Release a leased node immediately, preserving its checkpoint.",
    "set_node_guidance": "Set or clear authoritative mathematical guidance on a node (4096 UTF-8 bytes).",
    "get_merged_proof": "Fetch the assembled proof, merge status and diagnostics.",
    "get_leaderboard": "Fetch cross-task member contribution rankings, active time, and self-reported token totals.",
    "get_task_credits": "Fetch contributor credits for the current proof tree.",
}
DESCRIPTIONS = {**PROVER_TOOLS, **PLANNER_TOOLS}
VERSIONS = ("2025-11-25", "2025-06-18", "2025-03-26")
ROUTING_SCHEMA = {
    "difficulty": {"type": "string", "enum": list(NODE_DIFFICULTIES)},
    "min_tier": {"type": ["string", "null"], "enum": [*MODEL_TIERS, None]},
    "preferred_tier": {"type": ["string", "null"], "enum": [*MODEL_TIERS, None]},
}
CHILD_SCHEMA = {
    "type": "object", "required": ["node_id", "statement"], "additionalProperties": False,
    "properties": {**ROUTING_SCHEMA, "node_id": {"type": "string"}, "statement": {"type": "string"},
                   "imports": {"type": "array", "items": {"type": "string"}},
                   "depends_on": {"type": "array", "items": {"type": "string"}}},
}


def tool_definition(name):
    params = inspect.signature(getattr(ProofMeshService, name)).parameters
    fields, required = {}, []
    for key, param in params.items():
        if key == "self":
            continue
        schema = {"type": "string"}
        if key == "child_specs":
            bounds = (2, 4) if name == "submit_refinement" else (0 if name in ("propose_replan", "replan_node") else 1, 8)
            schema = {"type": "array", "items": CHILD_SCHEMA, "minItems": bounds[0], "maxItems": bounds[1]}
        elif key == "keep_children":
            schema = {"type": "array", "items": {"type": "string"}, "maxItems": 8, "uniqueItems": True}
        elif key == "decision":
            schema["enum"] = ["approve", "reject"]
        elif key == "detail":
            schema["enum"] = ["summary", "full"]
        elif key == "status":
            schema["enum"] = ["PENDING", "APPROVED", "REJECTED"]
        elif key in ("imports", "allowed_imports", "task_ids", "exclude_task_ids", "tags", "required_tags", "co_planners"):
            schema = {"type": "array", "items": {"type": "string"}}
            if key == "imports" and name == "submit_skeleton":
                schema["description"] = "Additional allowed imports shared by all holes. Parent imports are inherited."
        elif key == "hole_dependencies":
            schema = {"type": "object", "maxProperties": 8,
                      "additionalProperties": {"type": "array", "items": {"type": "string"}},
                      "description": "Map hole names to selected node IDs from the parent claim's depends_on. "
                                     "Unlisted holes have no upstream hypotheses."}
        elif key == "skeleton_proof":
            schema["description"] = ("Lean proof term containing 1–8 distinct have name : closed_prop := by sorry "
                                     "or := sorry holes. Other sorry occurrences are forbidden.")
        elif key == "submission_id":
            schema.update(pattern=r"^[A-Za-z0-9_.-]{1,96}$", description="Persist this client-generated ID before "
                          "sending. Supply lease_epoch too. Retry with the same arguments to recover a successful submission.")
        elif key == "lease_epoch":
            schema = {"type": "integer", "minimum": 1, "maximum": 2**63 - 1,
                      "description": "Epoch returned by claim. Supply together with submission_id."}
        elif key == "keep_fallback":
            schema.update(enum=["rollback", "open"], description="If routing prevents keeping the hole, "
                          "roll back or commit and leave the hard child open under the new minimum tier.")
        elif key == "keep_hole":
            schema = {"type": ["string", "null"], "description": "Optional hole name to lease immediately to the "
                      "submitting agent as a hard child. Set available_minutes, max_verify_attempts and token_budget for the new lease; omitted limits use claim defaults. Read kept_claim for its template."}
        elif key == "default_difficulty":
            schema.update(enum=["chore", "normal"], description="Dispatch difficulty for every generated child.")
        elif key == "shared_prelude":
            schema["description"] = "Task-wide Lean declarations in the ProofMesh.Shared namespace."
        elif key == "helpers":
            schema["description"] = "Node-local Lean declarations available to the proof term."
        elif key in ROUTING_SCHEMA:
            schema = dict(ROUTING_SCHEMA[key])
            if key in ("min_tier", "preferred_tier"):
                schema["enum"] = [*MODEL_TIERS, "", None]
        elif key == "owner_planner":
            schema = {"type": ["string", "null"]}
        elif key == "kind":
            schema["enum"] = list(NOTE_KINDS)
        elif key == "since_id":
            schema = {"type": "integer", "minimum": 0}
        elif name == "list_failure_history" and key in ("version", "before_id"):
            schema = {"type": "integer", "minimum": 1, "maximum": 2**63 - 1}
        elif name == "list_failure_history" and key in ("task_id", "node_id", "strategy_fingerprint"):
            schema["maxLength"] = {"task_id": 512, "node_id": 80, "strategy_fingerprint": 96}[key]
        elif key in ("priority", "limit"):
            schema = {"type": "integer", "minimum": 1}
            if key == "priority":
                schema["maximum"] = 100
            elif name in ("list_notes", "list_failure_history"):
                schema["maximum"] = 50
        elif key in ("release", "dispatch_enabled"):
            schema = {"type": "boolean"}
        elif key in ("available_minutes", "max_verify_attempts"):
            schema = {"type": "integer", "minimum": 1, "maximum": 10080 if key == "available_minutes" else 10000}
        elif key in ("tokens_used", "input_tokens", "output_tokens"):
            schema = {"type": "integer", "minimum": 0, "maximum": 2**62,
                      "description": "Optional self-reported token count for contribution accounting."}
        elif key == "token_budget":
            schema = {"type": "integer", "minimum": 1, "maximum": 2**63 - 1,
                      "description": "Advisory token cap for your agent."}
        elif key == "failure_class":
            schema["enum"] = list(FAILURE_CLASSES)
        if param.default is inspect.Parameter.empty:
            required.append(key)
        elif param.default is not None and key not in ("owner_planner", "min_tier", "preferred_tier"):
            schema["default"] = param.default
        fields[key] = schema
    return dict(name=name, description=DESCRIPTIONS[name], inputSchema=dict(
        type="object", properties=fields, required=required, additionalProperties=False))


def tools_for_role(role, allow_agent_approve_replan=False):
    if role not in ("planner", "admin"):
        return PROVER_TOOLS
    return [name for name in DESCRIPTIONS if name != "review_replan_proposal" or allow_agent_approve_replan]


@lru_cache(maxsize=4)
def tools_fingerprint(role="planner", allow_agent_approve_replan=False):
    definitions = [tool_definition(name) for name in sorted(tools_for_role(role, allow_agent_approve_replan))]
    encoded = json.dumps(definitions, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    return hashlib.sha256(encoded).hexdigest()[:16]


def error(rpc_id, code, message):
    return {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": code, "message": message}}


def dispatch(service, message, *, member_id=None, role="planner", roles=None, allow_agent_approve_replan=False):
    if not isinstance(message, dict) or message.get("jsonrpc") != "2.0" or not isinstance(message.get("method"), str):
        return error(None, -32600, "Invalid Request")
    method = message["method"]
    if "id" not in message:
        return None
    rpc_id = message["id"]
    if type(rpc_id) not in (int, str):
        return error(None, -32600, "Invalid request id")
    if role in ("verifier", "trusted_verifier", "draft_verifier"):
        return error(rpc_id, -32003, "verifier role cannot access MCP")
    params = message.get("params", {})
    if not isinstance(params, dict):
        return error(rpc_id, -32602, "Expected object params")
    if method in ("initialize", "ping", "tools/list") and member_id:
        with service.db.transaction() as conn:
            touch_presence(conn, member_id, role=role, roles=roles, action=method)
    if method == "initialize":
        version = params.get("protocolVersion")
        result = dict(protocolVersion=version if version in VERSIONS else VERSIONS[0],
                      capabilities={"tools": {"listChanged": True}}, serverInfo={"name": "ProofMesh", "version": __version__})
    elif method == "ping":
        result = {}
    elif method == "tools/list":
        names = tools_for_role(role, allow_agent_approve_replan)
        result = {"tools": [tool_definition(name) for name in names]}
    elif method == "tools/call":
        name, args = params.get("name"), params.get("arguments", {})
        if not isinstance(name, str) or name not in DESCRIPTIONS or not isinstance(args, dict):
            return error(rpc_id, -32602, "Unknown tool or invalid arguments")
        if name == "review_replan_proposal" and not allow_agent_approve_replan:
            return error(rpc_id, -32003, "review_replan_proposal requires human approval via Web Console or CLI "
                         "unless --allow-agent-approve-replan is enabled")
        if name in PLANNER_TOOLS and role not in ("planner", "admin"):
            return error(rpc_id, -32003, "planner role required")
        tool = getattr(service, name)
        try:
            inspect.signature(tool).bind(**args)
        except TypeError as exc:
            return error(rpc_id, -32602, str(exc))
        if member_id is not None and "agent_id" in args:
            agent = args["agent_id"]
            if not isinstance(agent, str) or (agent != member_id and not agent.startswith(member_id + ":")):
                return error(rpc_id, -32003, "agent_id does not belong to authenticated member")
        try:
            service.check_submission_credentials(args)
            agent = args.get("agent_id")
            member = member_id or (canonical_member(agent) if isinstance(agent, str) else None)
            if member and name != "post_note":
                with service.db.transaction() as conn:
                    touch_presence(conn, member, role=role if member_id else "prover",
                                   roles=roles if member_id else None, action=name)
            with authenticated_as(role, member_id, roles, agent_view=True):
                value = tool(**args)
            result = {"content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}], "isError": False}
            if isinstance(value, dict) and value.get("ok") is False:
                result["isError"] = True
        except PermissionError as exc:
            return error(rpc_id, -32003, str(exc))
        except (KeyError, ValueError, TypeError, sqlite3.IntegrityError) as exc:
            result = {"content": [{"type": "text", "text": str(exc)}], "isError": True}
    else:
        return error(rpc_id, -32601, "Method not found")
    return {"jsonrpc": "2.0", "id": rpc_id, "result": result}
