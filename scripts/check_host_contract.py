#!/usr/bin/env python3
"""Check the six phase-one read endpoints on a running ProofMesh Host."""

import argparse
from contextlib import closing
from http.client import HTTPConnection, HTTPException, HTTPSConnection
import json
import os
import re
import sys
from urllib.parse import urlsplit


class ContractError(Exception):
    """The Host response did not meet the HTTP contract."""


def require(condition, message):
    if not condition:
        raise ContractError(message)


def require_fields(payload, label, /, **fields):
    require(isinstance(payload, dict), f"{label} must return an object")
    for field, kind in fields.items():
        require(type(payload.get(field)) is kind, f"{label} field {field} must be {kind.__name__}")


def require_tasks(tasks, label, expected_task_id):
    require(isinstance(tasks, list), f"{label} must contain a list of tasks")
    for index, task in enumerate(tasks):
        require_fields(task, f"{label}[{index}]", task_id=str, module_name=str, status=str, open_nodes=int)
    if expected_task_id is not None:
        require(any(task["task_id"] == expected_task_id for task in tasks), f"{label} omitted the expected task")


def check_host_contract(base_url, member_token, verifier_token, *, expected_task_id=None):
    """Run the same read-only HTTP checks against any compatible fixture Host."""
    try:
        url = urlsplit(base_url)
        port = url.port
    except ValueError:
        raise ContractError("invalid Host base URL") from None
    require(
        url.scheme in ("http", "https") and url.hostname and url.username is None and not url.query and not url.fragment,
        "Host base URL must be HTTP(S), without user info, query, or fragment",
    )
    require(member_token and verifier_token and member_token != verifier_token, "use distinct member and verifier tokens")

    connection_type = HTTPSConnection if url.scheme == "https" else HTTPConnection
    with closing(connection_type(url.hostname, port, timeout=5)) as connection:
        def get(path, *, status=200, token=None, etag=None):
            headers = {"Accept": "application/json"}
            if token is not None:
                headers["Authorization"] = f"Bearer {token}"
            if etag is not None:
                headers["If-None-Match"] = etag
            try:
                connection.request("GET", url.path.rstrip("/") + path, headers=headers)
                with connection.getresponse() as response:
                    require(response.status == status, f"GET {path} expected HTTP {status}, got {response.status}")
                    response_etag = response.getheader("ETag")
                    raw = response.read()
                    if status == 304:
                        return None, response_etag
                    media_type = response.headers.get_content_type()
            except (HTTPException, OSError, ValueError):
                raise ContractError(f"GET {path} failed before receiving the expected response") from None
            require(media_type == "application/json", f"GET {path} expected application/json")
            try:
                return json.loads(raw), response_etag
            except (UnicodeError, ValueError):
                raise ContractError(f"GET {path} returned invalid JSON") from None

        runtime, _ = get("/api/runtime")
        require_fields(runtime, "/api/runtime", service=str, version=str, backend=str, api_mode=str,
                       database_backend=str, public_dashboard=bool, auth_required=bool)
        require(runtime["service"] == "ProofMesh", "/api/runtime expected the ProofMesh service")
        require(runtime["api_mode"] == "headless" and runtime["database_backend"] == "postgresql",
                "/api/runtime expected headless PostgreSQL Host")
        require(runtime["public_dashboard"] and runtime["auth_required"],
                "/api/runtime expected a public dashboard and a protected API")

        error, _ = get("/api/health", status=401)
        require_fields(error, "/api/health HTTP 401", error=str)
        health, _ = get("/api/health", token=member_token)
        require_fields(health, "/api/health", ok=bool, version=str, backend=str, api_mode=str, database_backend=str,
                       verifier_mode=str)
        require(health["ok"], "/api/health expected ok to be true")
        require(health["api_mode"] == "headless" and health["database_backend"] == "postgresql",
                "/api/health expected headless PostgreSQL Host")

        live_path = "/api/cluster/live?public=1"
        snapshot, etag = get(live_path)
        require_fields(snapshot, live_path, runtime=dict, online=dict, outcomes=dict, tasks_summary=list,
                       model_tiers_summary=dict, recent_activity=dict)
        require_fields(snapshot["online"], f"{live_path} online", total_nodes=int)
        require_fields(snapshot["outcomes"], f"{live_path} outcomes", tasks_total=int)
        require_fields(snapshot["recent_activity"], f"{live_path} recent_activity", recent_notes=list)
        require(snapshot["recent_activity"]["recent_notes"] == [], f"{live_path} returned private notes")
        require_tasks(snapshot["tasks_summary"], f"{live_path} tasks_summary", expected_task_id)
        public_json = json.dumps(snapshot, ensure_ascii=False)
        require(member_token not in public_json and verifier_token not in public_json,
                f"{live_path} exposed a configured test credential")
        require(etag is not None and re.fullmatch(r'(?:W/)?"[^"\r\n]*"', etag), f"{live_path} expected an ETag")
        _, matching_etag = get(live_path, status=304, etag=etag)
        require(matching_etag == etag, f"{live_path} returned a different ETag with HTTP 304")

        tiers, _ = get("/api/models/tiers")
        require_fields(tiers, "/api/models/tiers", sources=list, tiers=dict, difficulty_target_rank=dict)
        require(tiers["tiers"], "/api/models/tiers expected at least one tier")
        for tier in tiers["tiers"].values():
            require_fields(tier, "/api/models/tiers tier", rank=int, label=str, models=list)

        notices, _ = get("/api/site-notices")
        require_fields(notices, "/api/site-notices", notices=list, next_cursor=int)
        error, _ = get("/api/site-notices?unread=invalid", status=400)
        require_fields(error, "/api/site-notices HTTP 400", error=str)

        error, _ = get("/api/tasks", status=401)
        require_fields(error, "/api/tasks HTTP 401", error=str)
        error, _ = get("/api/tasks", status=403, token=verifier_token)
        require_fields(error, "/api/tasks HTTP 403", error=str)
        tasks, _ = get("/api/tasks", token=member_token)
        require_tasks(tasks, "/api/tasks", expected_task_id)
        error, _ = get("/api/tasks?ready_only=invalid", status=400, token=member_token)
        require_fields(error, "/api/tasks HTTP 400", error=str)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default=os.getenv("PROOFMESH_BASE_URL"),
                        help="Host URL (defaults to PROOFMESH_BASE_URL)")
    parser.add_argument("--task-id", default=os.getenv("PROOFMESH_CONTRACT_TASK_ID"),
                        help="optional fixture task expected in both task lists (defaults to PROOFMESH_CONTRACT_TASK_ID)")
    args = parser.parse_args(argv)
    if not args.base_url:
        parser.error("provide --base-url or set PROOFMESH_BASE_URL")
    try:
        check_host_contract(args.base_url, os.getenv("PROOFMESH_CONTRACT_MEMBER_TOKEN"),
                            os.getenv("PROOFMESH_CONTRACT_VERIFIER_TOKEN"), expected_task_id=args.task_id)
    except ContractError as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    print("PASS ProofMesh Host contract (6 endpoints)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
