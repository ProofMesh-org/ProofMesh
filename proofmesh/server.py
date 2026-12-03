"""Threaded stateless MCP/REST server and lease reconciler."""

import argparse
import hmac
import ipaddress
import json
import logging
import math
import os
import re
import sqlite3
import threading
import time
from collections import Counter, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

from . import __version__
from .admin import AdminSettings, StaleSetting
from .dashboard import render
from .db import ProofMeshDB, touch_presence
from .demo_task import seed_demo
from .invites import VERIFIER_ROLES, credential_pattern, member_roles, static_token_map
from .local_config import add_l1_options, add_local_options, load_verifier_config, resolve_local_paths
from .model_tiers import load_tier_overrides
from .rpc import dispatch, error, tools_fingerprint
from .service import ProofMeshService, authenticated_as, member_identifier
from .verifier import Verifier
from .verifier_pool import LeaseConflict, RemoteVerifier


class Handler(BaseHTTPRequestHandler):
    def setup(self):
        super().setup()
        self.connection.settimeout(30)

    def handle_one_request(self):
        self.request_slot = None
        try:
            super().handle_one_request()
        finally:
            if self.request_slot is not None:
                self.request_slot.release()

    def parse_request(self):
        if not super().parse_request():
            return False
        worker = self.command == "POST" and urlsplit(self.path).path.startswith("/api/verifiers/")
        if worker and self.server.worker_reserve:
            return True
        if not self.server.client_connections.acquire(blocking=False):
            self.close_connection = True
            self.reply(503, {"error": "connection limit reached"})
            return False
        self.request_slot = self.server.client_connections
        return True

    def _client_ip(self):
        peer = self.client_address[0]
        hops = self.server.trust_proxy_hops
        if not hops or not ipaddress.ip_address(peer).is_loopback:
            return peer
        chain = ",".join(self.headers.get_all("X-Forwarded-For", [])).split(",")
        if len(chain) >= hops:
            try:
                return str(ipaddress.ip_address(chain[-hops].strip()))
            except ValueError:
                pass
        return peer

    def log_request(self, code="-", size="-"):
        logging.getLogger(__name__).debug("HTTP response %s (%s bytes)", code, size)

    def log_message(self, fmt, *args):
        # Request targets can contain credentials in paths or query parameters.
        logging.getLogger(__name__).debug("HTTP request handled")

    def reply(self, status, value=None, *, html=False, mcp=False):
        if isinstance(value, bytes):
            data = value
        elif value is None:
            data = b""
        else:
            data = (value if html else json.dumps(value, ensure_ascii=False)).encode()
        self.send_response(status)
        self.send_header("Content-Type", ("text/html" if html else "application/json") + "; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        if html:
            self.send_header("Content-Security-Policy", "default-src 'self'; script-src 'self' 'unsafe-inline'; "
                             "style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'")
        if mcp:
            self.send_header("X-ProofMesh-Version", __version__)
            self.send_header("X-ProofMesh-Tools-Hash", tools_fingerprint(self.role, self.server.allow_agent_approve_replan))
        if status == 401:
            self.send_header("WWW-Authenticate", "Bearer")
        if status == 405:
            self.send_header("Allow", "POST")
        self.end_headers()
        if data:
            self.wfile.write(data)

    def allowed(self, *, public_live=False, redeem=False):
        origin = self.headers.get("Origin")
        if origin and origin not in self.server.origins:
            self.reply(403, {"error": "origin denied"})
            return False
        self.role, self.roles, self.member_id = "planner", frozenset({"planner"}), None
        self.public_view = False
        if redeem:
            return True
        self.trusted_verifier = True  # Local host mode without credentials.
        matched = None
        if (self.server.credentials or self.server.public_dashboard or self.server.has_dynamic_tokens()
                or self.server.has_any_invites()):
            self.trusted_verifier = False
            supplied = self.headers.get("Authorization", "").encode()
            for secret, identity in self.server.credentials.items():
                if hmac.compare_digest(supplied, ("Bearer " + secret).encode()):
                    matched = identity
                    role, roles, member = identity
                    self.trusted_verifier = (member is None or bool(roles & {"verifier", "trusted_verifier", "admin"}))
            if matched is None and supplied.startswith(b"Bearer "):
                matched = self.server.service.authenticate_dynamic_token(self.headers["Authorization"][7:])
                if matched is not None and "trusted_verifier" in matched[1]:
                    self.trusted_verifier = True
            if matched is None:
                if public_live and self.server.public_dashboard:
                    self.public_view = True
                    return True
                self.reply(401, {"error": "bearer token required"})
                return False
            self.role, self.roles, self.member_id = matched
        path = urlsplit(self.path).path
        admin = self.role == "admin" or (self.role, self.member_id) == ("planner", None)
        if path.startswith("/api/admin/") and (matched is None or not admin):
            self.reply(403, {"error": "admin role required"})
            return False
        if self.roles <= VERIFIER_ROLES and not (
                (self.command == "GET" and path in ("/api/health", "/api/verifiers", "/api/cluster/live", "/api/models/tiers")) or path.startswith("/api/verifiers/")):
            self.reply(403, {"error": "verifier role restricted to worker endpoints"})
            return False
        return True

    def planner_presence(self, action):
        if self.member_id and self.role in ("planner", "admin"):
            with self.server.service.db.transaction() as conn:
                touch_presence(conn, self.member_id, role=self.role, roles=self.roles, action=action)

    def page(self):
        return render(self.server.service.metacognition_enabled)

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/admin":
            # The login shell contains no admin settings. The API authorizes every read and write.
            return self.reply(200, render(), html=True)
        shell = path in ("/", "/live", "/status")
        if shell and not self.headers.get("Authorization") and (
                self.server.public_dashboard or not self.server.has_any_invites()):
            return self.reply(200, self.page(), html=True)
        if not self.allowed(public_live=path in ("/api/cluster/live", "/api/models/tiers")):
            return
        service = self.server.service
        if shell:
            return self.reply(200, self.page(), html=True)
        if path == "/api/admin/overview":
            return self.reply(200, self.server.admin_settings.overview())
        if path == "/api/admin/settings":
            return self.reply(200, self.server.admin_settings.snapshot())
        if path.startswith("/api/") and not self.public_view:
            self.planner_presence("view_cluster" if path == "/api/cluster/live" else "view_blackboard")
        if path == "/api/admin/invites":
            return self.reply(200, service.list_invites())
        if path == "/api/admin/tokens":
            return self.reply(200, service.list_member_tokens(static_identities=self.server.credentials.values()))
        if path == "/api/cluster/live":
            public = self.public_view or self.roles <= VERIFIER_ROLES
            # Only anonymous snapshots are cached; every authenticated reader gets current state.
            if self.public_view and self.server.public_live_cache_seconds:
                return self.reply(200, self.server.cached_public_live())
            snapshot = service.get_cluster_live(host_started_at=self.server.started_at, public=public)
            # Previously stored display names, tags or notes may contain a current credential.
            return self.reply(200, self.server.redact_public_metadata(snapshot))
        if path == "/api/verifiers":
            return self.reply(200, service.get_cluster_verifiers())
        if path == "/api/health":
            return self.reply(200, {"ok": True, "backend": service.verifier.backend,
                                    "version": __version__, "tools_fingerprint": tools_fingerprint(self.role, self.server.allow_agent_approve_replan),
                                    "l1_sandbox": getattr(service.verifier, "active_sandbox", "remote"),
                                    "unsafe_host_l1": getattr(service.verifier, "unsafe_host_l1", False),
                                    "verifier_mode": getattr(service.verifier, "mode", "local"),
                                    **({"allow_agent_approve_replan": True} if self.server.allow_agent_approve_replan else {}),
                                    "role": self.role, "roles": sorted(self.roles), "member_id": self.member_id})
        if path == "/api/leaderboard":
            return self.reply(200, service.get_leaderboard())
        if path == "/api/tasks":
            return self.reply(200, service.list_tasks())
        if path == "/mcp":
            return self.reply(405)
        parts = path.strip("/").split("/")
        try:
            if path == "/api/models/tiers":
                query = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                model_id = query.get("model_id", [None])[0]
                if model_id is not None and self.server.credential_pattern.search(model_id):
                    raise ValueError("invalid model_id")
                return self.reply(200, self.server.redact_public_metadata(service.get_model_tiers(model_id)))
            if path == "/api/dispatch/queue":
                query = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                return self.reply(200, service.get_dispatch_queue(
                    model_family=query.get("model_family", ["unknown"])[0], required_tags=query.get("required_tags"),
                    limit=int(query.get("limit", ["50"])[0]), model_id=query.get("model_id", ["unknown"])[0]))
            if parts[:2] == ["api", "tasks"]:
                if len(parts) == 4 and parts[3] == "proposals":
                    query = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                    if query.keys() - {"status"} or len(query.get("status", [])) > 1:
                        raise ValueError("invalid proposals query")
                    with authenticated_as(self.role, self.member_id, self.roles):
                        return self.reply(200, service.list_replan_proposals(parts[2], query.get("status", [None])[0]))
                if len(parts) == 4 and parts[3] == "notes":
                    query = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                    if query.keys() - {"limit", "since_id", "kind", "node_id"} or any(len(v) != 1 for v in query.values()):
                        raise ValueError("invalid notes query")
                    filters = {k: int(v[0]) if k in ("limit", "since_id") else v[0] for k, v in query.items()}
                    return self.reply(200, service.list_notes(parts[2], **filters))
                if len(parts) == 3:
                    return self.reply(200, service.get_task_overview(parts[2]))
                if len(parts) == 4 and parts[3] == "verifications":
                    return self.reply(200, service.list_verifications(parts[2]))
                if len(parts) == 4 and parts[3] == "merged":
                    if self.role not in ("planner", "admin"):
                        return self.reply(403, {"error": "planner role required"})
                    return self.reply(200, service.get_merged_proof(parts[2]))
                if len(parts) == 4 and parts[3] == "credits":
                    return self.reply(200, service.get_task_credits(parts[2]))
                if len(parts) == 4 and parts[3] == "metacognition":
                    if self.role not in ("planner", "admin"):
                        return self.reply(403, {"error": "planner role required"})
                    query = parse_qs(urlsplit(self.path).query, keep_blank_values=True)
                    if query.keys() - {"detail"} or len(query.get("detail", [])) > 1:
                        raise ValueError("invalid metacognition query")
                    detail = query.get("detail", ["summary"])[0]
                    return self.reply(200, service.get_metacognition_report(parts[2], detail=detail))
        except ValueError as exc:
            return self.reply(400, {"error": str(exc)})
        except KeyError:
            pass
        self.reply(404, {"error": "not found"})

    def do_POST(self):
        path = urlsplit(self.path).path
        redeem = path == "/api/invites/redeem"
        if not self.allowed(redeem=redeem):
            return
        if redeem and not self.server.allow_invite_attempt(self._client_ip()):
            return self.reply(429, {"error": "too many invite attempts; try again later"})
        revoke = re.fullmatch(r"/api/admin/(invites|tokens)/([^/]+)/revoke", path)
        trust = re.fullmatch(r"/api/admin/tokens/([^/]+)/trust", path)
        settings = path == "/api/admin/settings"
        create_invite = path == "/api/admin/invites"
        node_route = re.fullmatch(r"/api/tasks/([^/]+)/nodes/([^/]+)/(replan|guidance|release|routing)", path)
        policy_route = re.fullmatch(r"/api/tasks/([^/]+)/policy", path)
        proposals = re.fullmatch(r"/api/tasks/([^/]+)/proposals", path)
        review = re.fullmatch(r"/api/tasks/([^/]+)/(?:replan-)?proposals/([^/]+)/review", path)
        notes_route = re.fullmatch(r"/api/tasks/([^/]+)/notes", path)
        job_route = re.fullmatch(r"/api/verifiers/jobs/([^/]+)/(heartbeat|complete)", path)
        worker_route = path in ("/api/verifiers/heartbeat", "/api/verifiers/jobs/claim") or job_route
        if (path not in ("/mcp", "/api/tasks") and not
                (node_route or proposals or review or policy_route or notes_route or worker_route or redeem or settings or create_invite or revoke or trust)):
            return self.reply(404, {"error": "not found"})
        if (review and not self.server.allow_agent_approve_replan and self.role != "admin"
                and (self.role, self.member_id) != ("planner", None)):
            return self.reply(403, {"error": "replan review requires an admin or the host planner"})
        if worker_route:
            if not self.trusted_verifier and self.roles.isdisjoint(VERIFIER_ROLES):
                return self.reply(403, {"error": "verifier role required"})
            if getattr(self.server.service.verifier, "mode", "local") != "remote":
                return self.reply(400, {"error": "remote verifier mode required"})
        elif not redeem and not notes_route and not proposals and path != "/mcp" and self.role not in ("planner", "admin"):
            return self.reply(403, {"error": "planner role required"})
        if self.headers.get_content_type() != "application/json":
            return self.reply(415, {"error": "expected application/json"})
        try:
            length = int(self.headers.get("Content-Length", ""))
            limit = 4096 if redeem or settings else 4 * 1024 * 1024 if path == "/mcp" else 16 * 1024 * 1024
            if not 0 <= length <= limit:
                return self.reply(413, {"error": "request too large"})
            data = json.loads(self.rfile.read(length))
        except (ValueError, RecursionError):
            return self.reply(400, error(None, -32700, "Parse error"))
        service = self.server.service
        if path == "/mcp":
            response = dispatch(service, data, member_id=self.member_id, role=self.role, roles=self.roles,
                                allow_agent_approve_replan=self.server.allow_agent_approve_replan)
            return self.reply(202 if response is None else 200, response, mcp=True)
        try:
            if settings:
                try:
                    result = self.server.admin_settings.update(data, self.member_id or "host")
                except StaleSetting as exc:
                    return self.reply(409, {"error": str(exc)})
                except OSError:
                    return self.reply(503, {"error": "保存失败，请检查 Host 配置文件目录及写入权限"})
                return self.reply(200, result)
            if redeem:
                if not isinstance(data, dict) or not ({"code", "member_id"} <= set(data) <= {"code", "member_id", "roles"}):
                    raise ValueError("expected code and member_id")
                return self.reply(201, service.redeem_invite(**data, reserved_members=self.server.reserved_members))
            if create_invite:
                if not isinstance(data, dict) or data.keys() - {"role", "roles", "max_uses", "expires_hours", "note"}:
                    raise ValueError("invalid invite arguments")
                return self.reply(201, service.create_invite(**data, created_by=self.member_id))
            if revoke:
                method = service.revoke_invite if revoke[1] == "invites" else service.revoke_member_token
                return self.reply(200, method(revoke[2]))
            if trust:
                if not isinstance(data, dict) or set(data) != {"trusted"} or type(data["trusted"]) is not bool:
                    raise ValueError("expected boolean trusted")
                return self.reply(200, service.set_member_token_trusted(trust[1], data["trusted"]))
            service.check_submission_credentials(data)
            if proposals or review:
                if not isinstance(data, dict):
                    raise ValueError("expected proposal arguments")
                with authenticated_as(self.role, self.member_id, self.roles):
                    with service.db.transaction(write=False) as conn:
                        if review:
                            scoped = conn.execute("SELECT 1 FROM replan_proposals WHERE task_id=? AND proposal_id=?",
                                                  review.groups()).fetchone()
                        else:
                            scoped = conn.execute("SELECT 1 FROM nodes WHERE task_id=? AND node_id=?",
                                                  (proposals[1], data["target_node_id"])).fetchone()
                        if not scoped:
                            raise KeyError("unknown target")
                    if review:
                        return self.reply(200, service.review_replan_proposal(review[2], **data))
                    return self.reply(201, service.propose_replan(**data))
            if notes_route:
                if not isinstance(data, dict) or data.keys() - {"content", "kind", "node_id", "agent_id"}:
                    raise ValueError("invalid note arguments")
                with authenticated_as(self.role, self.member_id, self.roles):
                    return self.reply(201, service.post_note(notes_route[1], **data))
            if worker_route:
                if not isinstance(data, dict) or data.keys() & {"member_id", "trusted"}:
                    raise ValueError("expected worker arguments")
                pool = service.verifier
                if job_route:
                    job_id, action = job_route.groups()
                    if action == "heartbeat":
                        value = pool.heartbeat_job(job_id, member_id=self.member_id, trusted=self.trusted_verifier, **data)
                    else:
                        if "result" in data:
                            data["result_payload"] = data.pop("result")
                        value = pool.complete_job(job_id, member_id=self.member_id, trusted=self.trusted_verifier, **data)
                elif path == "/api/verifiers/heartbeat":
                    value = pool.record_heartbeat(member_id=self.member_id, trusted=self.trusted_verifier, **data)
                else:
                    value = pool.claim_job(member_id=self.member_id, trusted=self.trusted_verifier, **data)
                return self.reply(200, value)
            self.planner_presence(node_route[3] if node_route else "update_task_policy" if policy_route else "create_task")
            with authenticated_as(self.role, self.member_id, self.roles):
                if policy_route:
                    return self.reply(200, service.update_task_policy(policy_route[1], **data))
                if node_route:
                    task_id, node_id, action = node_route.groups()
                    with service.db.transaction(write=False) as conn:
                        if service._node(conn, node_id)["task_id"] != task_id:
                            raise KeyError(node_id)
                    tool = {"replan": service.replan_node, "guidance": service.set_node_guidance,
                            "release": service.force_release_node, "routing": service.set_node_routing}[action]
                    return self.reply(200, tool(node_id, **data))
                task = service.create_task(**data)
                self.reply(201, task)
        except (FileExistsError, LeaseConflict) as exc:
            self.reply(409, {"error": str(exc)})
        except PermissionError as exc:
            self.reply(403, {"error": str(exc)})
        except KeyError:
            self.reply(404, {"error": "not found"})
        except (ValueError, TypeError, sqlite3.IntegrityError) as exc:
            self.reply(400, {"error": str(exc)})


class ProofMeshHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 64

    def process_request(self, request, client_address):
        if not self.connections.acquire(blocking=False):
            try:
                request.settimeout(0.1)
                request.sendall(b"HTTP/1.0 503 Service Unavailable\r\nContent-Length: 0\r\n"
                                b"X-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n")
            except OSError:
                pass
            finally:
                self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self.connections.release()
            raise

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.connections.release()

    def __init__(self, address, service, token=None, tokens=None, public_dashboard=None,
                 public_live_cache_seconds=None, allow_agent_approve_replan=False, *, trust_proxy_hops=0, max_connections=128,
                 admin_settings_file=None):
        if type(trust_proxy_hops) is not int or trust_proxy_hops < 0:
            raise ValueError("trust_proxy_hops must be a nonnegative integer")
        self.trust_proxy_hops = trust_proxy_hops
        self.worker_reserve = 4 if getattr(service.verifier, "mode", "local") == "remote" else 0
        self.connections = threading.BoundedSemaphore(max_connections + self.worker_reserve)
        self.client_connections = threading.BoundedSemaphore(max_connections)
        self.allow_agent_approve_replan = allow_agent_approve_replan
        if public_live_cache_seconds is None:
            public_live_cache_seconds = os.getenv("PROOFMESH_PUBLIC_LIVE_CACHE_SECONDS", "2")
        self.public_live_cache_seconds = float(public_live_cache_seconds)
        if not math.isfinite(self.public_live_cache_seconds) or self.public_live_cache_seconds < 0:
            raise ValueError("public live cache TTL must be finite and nonnegative")
        self._public_live_lock = threading.Lock()
        self._public_live_expires = 0
        self._public_live_data = None
        self.started_at = time.time()
        self.public_dashboard = (os.getenv("PROOFMESH_PUBLIC_DASHBOARD") == "1"
                                 if public_dashboard is None else public_dashboard)
        self.credentials = {}
        if tokens is not None:
            if not isinstance(tokens, dict) or not tokens:
                raise ValueError("expected a nonempty token map")
            for secret, identity in tokens.items():
                if not isinstance(identity, dict):
                    raise ValueError("invalid token identity")
                member = identity.get("member_id")
                role, roles = member_roles(identity)
                member = member_identifier(member)
                if not isinstance(secret, str) or not secret or secret == token:
                    raise ValueError("invalid or conflicting member credential")
                self.credentials[secret] = (role, roles, member)
        if token:
            self.credentials[token] = ("planner", frozenset({"planner"}), None)
        self.reserved_members = {member.strip() for _, _, member in self.credentials.values() if member is not None}
        self.credential_pattern = credential_pattern(self.credentials)
        self.invite_lock = threading.Lock()
        self.invite_attempts = deque()
        self.invite_counts = Counter()
        self.admin_settings = AdminSettings(self, service, admin_settings_file)
        super().__init__(address, Handler)
        self.service = service
        if self.credentials or self.public_dashboard:
            self.service.static_members = self.reserved_members
        else:
            self.service.static_members = None
        self.service.host_credential_pattern = self.credential_pattern
        with service.db.transaction() as conn:
            conn.execute("""INSERT OR REPLACE INTO verifier_host(singleton,mode,backend,worker_stale_seconds)
                            VALUES(1,?,?,?)""", (getattr(service.verifier, "mode", "local"), service.verifier.backend,
                                                  getattr(service.verifier, "worker_stale_seconds", 90)))
        self.origins = {f"http://{host}:{self.server_port}" for host in ("localhost", "127.0.0.1", address[0])}
        origin = os.getenv("PROOFMESH_ORIGIN")
        if origin:
            self.origins.add(origin)
        self.stop_reconciler = threading.Event()
        self.worker = threading.Thread(target=self._reconcile, daemon=True, name="lease-reconciler")
        self.worker.start()

    def cached_public_live(self):
        with self._public_live_lock:
            if self._public_live_data is None or time.monotonic() >= self._public_live_expires:
                snapshot = self.service.get_cluster_live(host_started_at=self.started_at, public=True)
                redacted = self.redact_public_metadata(snapshot)
                self._public_live_data = json.dumps(redacted, ensure_ascii=False).encode()
                self._public_live_expires = time.monotonic() + self.public_live_cache_seconds
            return self._public_live_data

    def has_dynamic_tokens(self):
        # Once a token has been issued, revoking the last one must not reopen anonymous access.
        with self.service.db.transaction(write=False) as conn:
            return conn.execute("SELECT 1 FROM member_tokens LIMIT 1").fetchone() is not None

    def has_any_invites(self):
        with self.service.db.transaction(write=False) as conn:
            return conn.execute("SELECT 1 FROM invite_codes LIMIT 1").fetchone() is not None

    def allow_invite_attempt(self, ip):
        with self.invite_lock:
            now = time.monotonic()
            while self.invite_attempts and self.invite_attempts[0][0] <= now - 60:
                _, expired_ip = self.invite_attempts.popleft()
                self.invite_counts[expired_ip] -= 1
                if not self.invite_counts[expired_ip]:
                    del self.invite_counts[expired_ip]
            if self.invite_counts[ip] >= 20:
                return False
            self.invite_attempts.append((now, ip))
            self.invite_counts[ip] += 1
            return True

    def redact_public_metadata(self, value):
        if isinstance(value, str):
            return self.credential_pattern.sub("[redacted]", value)
        if isinstance(value, list):
            return [self.redact_public_metadata(item) for item in value]
        if isinstance(value, dict):
            return {k: self.redact_public_metadata(v) for k, v in value.items()}
        return value

    def _reconcile(self):
        interval = min(30, max(1, self.service.db.lease_ttl // 3))
        while not self.stop_reconciler.wait(interval):
            self.service.db.reclaim_expired_leases()

    def server_close(self):
        if hasattr(self, "worker"):
            if hasattr(self.service.verifier, "close"):
                self.service.verifier.close()
            self.stop_reconciler.set()
            self.worker.join()
        super().server_close()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    add_local_options(parser)
    add_l1_options(parser)
    parser.add_argument("--allow-agent-approve-replan", action="store_true",
                        default=os.getenv("PROOFMESH_ALLOW_AGENT_APPROVE_REPLAN") == "1")
    parser.add_argument("--affinity-grace", type=float, default=os.getenv("PROOFMESH_AFFINITY_GRACE", "3"))
    parser.add_argument("--admin-settings-file", help="private JSON file for persistent operator adjustments")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--trust-proxy-hops", type=int, default=os.getenv("PROOFMESH_TRUST_PROXY_HOPS", "0"))
    parser.add_argument("--port", type=int, default=8765)
    parser.add_argument("--db", default="proofmesh.sqlite3")
    parser.add_argument("--lease-ttl", type=int)
    parser.add_argument("--verifier-mode", choices=("local", "remote"), default=os.getenv("PROOFMESH_VERIFIER_MODE", "local"))
    parser.add_argument("--job-lease-ttl", type=int, default=60)
    parser.add_argument("--remote-l2", action="store_true")
    parser.add_argument("--verifier-backend", choices=("lean", "mock"))
    parser.add_argument("--l1-timeout", type=int, help="L1 verification timeout in seconds")
    parser.add_argument("--l2-timeout", type=int, help="Docker preflight timeout in seconds")
    parser.add_argument("--max-concurrent-checks", type=int, help="maximum concurrent compiler processes")
    parser.add_argument("--token", default=os.environ.get("PROOFMESH_TOKEN"))
    parser.add_argument("--tokens-file", default=os.getenv("PROOFMESH_TOKENS_FILE"))
    parser.add_argument("--model-tiers-file", default=os.getenv("PROOFMESH_MODEL_TIERS_FILE"))
    parser.add_argument("--public-live-cache-seconds", type=float,
                        help="TTL for serialized anonymous snapshots (default 2, 0 disables caching)")
    parser.add_argument("--public-dashboard", action="store_true", default=os.getenv("PROOFMESH_PUBLIC_DASHBOARD") == "1",
                        help="allow anonymous access to the sanitized live snapshot")
    parser.add_argument("--metacognition", action="store_true",
                        default=os.getenv("PROOFMESH_METACOGNITION") == "1",
                        help="enable the opt-in Planner metacognition monitor (disabled by default)")
    parser.add_argument("--seed-demo", action="store_true")
    args = parser.parse_args(argv)
    if args.trust_proxy_hops < 0:
        parser.error("--trust-proxy-hops must be nonnegative")
    logging.basicConfig(level=logging.INFO)
    try:
        tokens = static_token_map(args.tokens_file)
        overrides = load_tier_overrides(args.model_tiers_file)
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
    db = ProofMeshDB(args.db, args.lease_ttl)
    try:
        if args.host not in ("127.0.0.1", "::1", "localhost") and not (args.token or tokens):
            with db.transaction(write=False) as conn:
                if not conn.execute("SELECT 1 FROM member_tokens UNION ALL SELECT 1 FROM invite_codes LIMIT 1").fetchone():
                    parser.error("refusing to bind non-loopback host without authentication")
        config = (load_verifier_config(args.config, auto_discover=not args.no_auto_discover)
                  if args.verifier_mode == "local" or args.config else {})
        timeouts = {key: getattr(args, key) if getattr(args, key) is not None else config.get(key)
                    for key in ("l1_timeout", "l2_timeout")}
        if args.verifier_mode == "remote":
            verifier = RemoteVerifier(db, args.verifier_backend or "lean", job_lease_ttl=args.job_lease_ttl,
                                      l2_enabled=args.remote_l2, affinity_grace_seconds=args.affinity_grace, **timeouts)
        else:
            paths = resolve_local_paths(args, config)
            concurrency = args.max_concurrent_checks
            if concurrency is None:
                concurrency = config.get("max_concurrency")
            with db.transaction(write=False) as conn:
                issued = conn.execute("SELECT EXISTS(SELECT 1 FROM member_tokens) OR EXISTS(SELECT 1 FROM invite_codes)").fetchone()[0]
            multi_member = bool(args.token or tokens or args.public_dashboard or issued
                                or args.host not in ("localhost", "127.0.0.1", "::1"))
            verifier = Verifier(args.verifier_backend or config.get("backend"), max_concurrency=concurrency,
                                require_l1_sandbox=multi_member,
                                unsafe_host_l1=bool(args.unsafe_host_l1 if args.unsafe_host_l1 is not None
                                                    else config.get("unsafe_host_l1")),
                                # The Host compiles source submitted by remote members, so a leftover
                                # PROOFMESH_UNSAFE_HOST_L1 must not be able to drop its sandbox requirement.
                                allow_unsafe_host_env=False,
                                l1_sandbox=args.l1_sandbox or config.get("l1_sandbox"),
                                l1_image=args.l1_image or config.get("l1_image"),
                                l1_memory_limit=args.l1_memory_limit or config.get("l1_memory_limit"),
                                project_dir=paths["lean_project"], lean_bin=paths["lean_bin"],
                                l2_image=args.l2_image or config.get("l2_image"), toolkit_dir=paths["toolkit_dir"],
                                goldbach_repo=paths["goldbach_repo"], **timeouts)
        service = ProofMeshService(db, verifier, tier_overrides=overrides,
                                   enable_metacognition=args.metacognition)
        with ProofMeshHTTPServer((args.host, args.port), service, args.token, tokens, args.public_dashboard,
                                 args.public_live_cache_seconds, args.allow_agent_approve_replan,
                                 trust_proxy_hops=args.trust_proxy_hops, admin_settings_file=args.admin_settings_file) as server:
            logging.info("ProofMesh listening on %s:%d (%s %s)", args.host, server.server_port,
                         verifier.mode, verifier.backend)
            # Remote workers must be able to claim the seed task's glue check.
            if args.seed_demo and verifier.mode == "remote":
                serving = threading.Thread(target=server.serve_forever)
                serving.start()
                try:
                    seed_demo(service)
                    serving.join()
                finally:
                    server.shutdown()
                    serving.join()
            else:
                if args.seed_demo:
                    seed_demo(service)
                server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        db.close()


if __name__ == "__main__":
    main()
