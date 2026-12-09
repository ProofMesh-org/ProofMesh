"""Line-delimited MCP endpoint, served by a local Engine."""

import argparse
import hashlib
import json
import math
import os
import signal
import sqlite3
import sys
import time
import uuid

from .db import ProofMeshDB
from .host_drain import (MAINTENANCE_ERROR, MAINTENANCE_MESSAGE, maintenance_marker)
from .rpc import dispatch, error
from .service import ProofMeshService
from .verifier import Verifier

BUDGETED_TOOLS = ("claim_next_node", "claim_node", "renew_lease", "verify_draft", "submit_refinement",
                  "submit_skeleton", "create_task", "replan_node", "claim_exploration", "claim_next_exploration", "renew_exploration",
                  "delegate_exploration", "check_exploration", "submit_exploration_candidate",
                  "guide_exploration_node", "apply_exploration_candidate", "review_exploration_candidate",
                  "resolve_exploration")
FINAL_HANDOFF_FIELDS = {"work_id", "agent_id", "epoch", "content", "category", "tokens_used"}
BUDGET_MESSAGE = "Local participant budget exceeded; call save_checkpoint(release=True) or report_failure and stop"
RESEARCH_BUDGET_MESSAGE = "Local participant budget exceeded; publish a final exploration handoff and stop"
CLAIM_TOOLS = ("claim_node", "claim_next_node", "submit_skeleton")
TERMINAL_TOOLS = ("submit_proof", "submit_refinement", "submit_skeleton", "report_failure")
MAINTENANCE_RPC_CODE = -32012


def maintenance_error(message, *, http_status=None):
    if not isinstance(message, dict) or "id" not in message:
        return None
    reply = error(message.get("id"), MAINTENANCE_RPC_CODE, MAINTENANCE_MESSAGE)
    details = {"error": MAINTENANCE_ERROR}
    if http_status is not None:
        details["http_status"] = http_status
    reply["error"]["data"] = details
    return reply


def budget_exceeded_message(args, started, calls, research=False):
    """Name the exhausted local limit so the model can decide how to settle the lease."""
    used = time.monotonic() - started
    limits = []
    if args.max_calls is not None:
        limits.append(f"calls {calls}/{args.max_calls}")
    if args.max_minutes is not None:
        limits.append(f"minutes {used / 60:.1f}/{args.max_minutes:g}")
    message = RESEARCH_BUDGET_MESSAGE if research else BUDGET_MESSAGE
    return f"{message} (local budget: {', '.join(limits)})" if limits else message


def request_succeeded(response):
    if not isinstance(response, dict) or "error" in response:
        return False
    result = response.get("result")
    return isinstance(result, dict) and not result.get("isError")


def claim_window(name, arguments, response):
    """Return the node lease carried by a claim reply, if the reply grants one."""
    if name not in CLAIM_TOOLS or not request_succeeded(response):
        return None
    content = response["result"].get("content")
    if not isinstance(content, list) or not content or not isinstance(content[0], dict):
        return None
    try:
        data = json.loads(content[0].get("text", ""))
    except (TypeError, ValueError):
        return None
    if name == "submit_skeleton":
        data = data.get("kept_claim") if isinstance(data, dict) else None
    if not isinstance(data, dict) or data.get("dispatched") is False:
        return None
    node_id, epoch = data.get("node_id"), data.get("lease_epoch")
    agent_id = arguments.get("agent_id") if isinstance(arguments, dict) else None
    if not isinstance(node_id, str) or type(epoch) is not int or (agent_id is not None and not isinstance(agent_id, str)):
        return None
    claim = {"node_id": node_id, "lease_epoch": epoch}
    if agent_id is not None:
        claim["agent_id"] = agent_id
    return claim


def digest_args(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).digest()


class LeaseTracker:
    def __init__(self):
        self.claims = {}
        self.verified = {}
        self.receipts = set()
        self.pending = {}

    @staticmethod
    def key(args):
        return args.get("agent_id"), args.get("node_id")

    def allow_submit(self, args):
        if not isinstance(args, dict) or not args.get("submission_id") or type(args.get("lease_epoch")) is not int:
            return False
        if digest_args(args) in self.receipts:
            return True
        if not isinstance(args.get("node_id"), str) or not isinstance(args.get("agent_id", ""), str):
            return False
        key = self.key(args)
        return (self.claims.get(key, {}).get("lease_epoch") == args["lease_epoch"]
                and digest_args([args.get("proof_body"), args.get("helpers", "")]) in self.verified.get(key, ()))

    def observe(self, name, args, response):
        if not isinstance(args, dict) or not request_succeeded(response):
            return
        if name in ("verify_draft", "submit_proof", "get_verification_job"):
            try:
                data = json.loads(response["result"]["content"][0]["text"])
            except (IndexError, KeyError, TypeError, ValueError):
                return
            if not isinstance(data, dict):
                return
            if name == "get_verification_job":
                if data.get("pending"):
                    return
                original = self.pending.pop(args.get("job_id"), None)
                if original is None:
                    return
                name, args = original
                data = data.get("result") or {}
            elif data.get("pending"):
                self.pending[data["job_id"]] = (name, args)
                return
            if not data.get("ok"):
                return
        key = self.key(args)
        current = self.claims.get(key)
        if current and args.get("lease_epoch", current["lease_epoch"]) == current["lease_epoch"]:
            if name == "verify_draft":
                self.verified.setdefault(key, set()).add(digest_args([args.get("proof_body"), args.get("helpers", "")]))
            if name in TERMINAL_TOOLS or (name == "save_checkpoint" and args.get("release") is True):
                if name == "submit_proof" and args.get("submission_id") and args.get("lease_epoch"):
                    self.receipts.add(digest_args(args))
                self.claims.pop(key)
                self.verified.pop(key, None)
        claim = claim_window(name, args, response)
        if claim:
            key = self.key(claim)
            if self.claims.get(key) != claim:
                self.verified.pop(key, None)
            self.claims[key] = claim


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", required=True)
    parser.add_argument("--verifier-backend", choices=("lean", "mock"))
    parser.add_argument("--toolkit-catalog", default=os.getenv("PROOFMESH_TOOLKIT_CATALOG"),
                        help="offline toolkit catalogue for local --db mode")
    parser.add_argument("--max-minutes", type=float, default=os.getenv("PROOFMESH_MAX_MINUTES"))
    parser.add_argument("--max-calls", type=int, default=os.getenv("PROOFMESH_MAX_CALLS"))
    parser.add_argument("--auto-release", action="store_true",
                        default=os.getenv("PROOFMESH_AUTO_RELEASE") == "1",
                        help="release an active node lease with save_checkpoint(release=True) when the proxy exits")
    parser.add_argument("--allow-agent-approve-replan", action="store_true",
                        default=os.getenv("PROOFMESH_ALLOW_AGENT_APPROVE_REPLAN") == "1")
    args = parser.parse_args()
    if args.max_minutes is not None and (not math.isfinite(args.max_minutes) or args.max_minutes < 0):
        parser.error("--max-minutes must be finite and non-negative")
    if args.max_calls is not None and args.max_calls < 0:
        parser.error("--max-calls must be non-negative")
    started = time.monotonic()
    calls = 0
    leases = LeaseTracker()
    service = None
    db = None
    maintenance = maintenance_marker(args.db)

    def terminate(signum, frame):
        raise SystemExit(0)

    for sig in (signal.SIGINT, signal.SIGTERM):
        try:
            signal.signal(sig, terminate)
        except (ValueError, OSError):
            pass
    try:
        for line in sys.stdin.buffer:
            tool_call = False
            try:
                message = json.loads(line)
            except (ValueError, RecursionError):
                response = error(None, -32700, "Parse error")
            else:
                try:
                    blocked = False
                    tool_call = isinstance(message, dict) and message.get("method") == "tools/call"
                    params = message.get("params") if isinstance(message, dict) else None
                    maintenance_blocked = maintenance.exists()
                    if not maintenance_blocked and db is None:
                        db = ProofMeshDB(args.db)
                        service = ProofMeshService(db, Verifier(args.verifier_backend),
                                                   import_signature_index=os.getenv("PROOFMESH_IMPORT_SIGNATURE_INDEX"),
                                                   toolkit_catalog=args.toolkit_catalog,
                                                   toolkit_verifier_ready_observed=False)
                        service.resume_verification_jobs()
                    if tool_call and not maintenance_blocked:
                        capped = ((args.max_calls is not None and calls >= args.max_calls)
                                  or (args.max_minutes is not None and time.monotonic() - started >= args.max_minutes * 60))
                        calls += 1
                        if capped and isinstance(params, dict):
                            name = params.get("name")
                            arguments = params.get("arguments")
                            handoff = (isinstance(arguments, dict) and arguments.get("category") == "handoff"
                                       and FINAL_HANDOFF_FIELDS.issuperset(arguments))
                            blocked = (name in BUDGETED_TOOLS or (name == "publish_exploration" and not handoff)
                                       or (name == "submit_proof" and not leases.allow_submit(arguments)))
                    if maintenance_blocked:
                        response = maintenance_error(message)
                    elif blocked:
                        budget_message = budget_exceeded_message(args, started, calls, "exploration" in name)
                        response = error(message["id"], -32010, budget_message) if "id" in message else None
                    else:
                        response = dispatch(service, message, allow_agent_approve_replan=args.allow_agent_approve_replan)
                except (OSError, ValueError, sqlite3.Error) as exc:
                    print(f"Engine error: {exc}", file=sys.stderr)
                    response = (None if isinstance(message, dict) and "id" not in message
                                else error(message.get("id") if isinstance(message, dict) else None,
                                           -32603, "Engine request failed"))
            if tool_call and isinstance(params, dict):
                leases.observe(params.get("name"), params.get("arguments", {}), response)
            if response is not None:
                sys.stdout.buffer.write((json.dumps(response, ensure_ascii=False) + "\n").encode("utf-8"))
                sys.stdout.buffer.flush()
    finally:
        can_release = args.auto_release and not maintenance.exists()
        submitting = {leases.key(arguments) for name, arguments in leases.pending.values() if name == "submit_proof"}
        for active_claim in leases.claims.values() if can_release else ():
            if leases.key(active_claim) in submitting:
                continue
            message = {"jsonrpc": "2.0", "id": "auto-release", "method": "tools/call", "params": {
                "name": "save_checkpoint", "arguments": {
                    **active_claim, "release": True,
                    "submission_id": "auto-release-" + uuid.uuid4().hex[:16]}}}
            try:
                reply = dispatch(service, message, allow_agent_approve_replan=args.allow_agent_approve_replan)
                if not request_succeeded(reply):
                    print("Auto-release rejected for", active_claim["node_id"], file=sys.stderr)
            except (OSError, ValueError, sqlite3.Error) as exc:
                print(f"Auto-release failed: {exc}", file=sys.stderr)
        if service:
            service.stop_verification_jobs()
        if db:
            db.close()


if __name__ == "__main__":
    main()
