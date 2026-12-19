"""Run local Lean checks for a ProofMesh Host over outbound HTTP(S)."""

import argparse
import json
import logging
import math
import os
import random
import platform
import re
import secrets
import shlex
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from contextlib import ExitStack, contextmanager
from functools import lru_cache, partial
from http.client import BadStatusLine, HTTPException, IncompleteRead
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlsplit, urlunsplit
from urllib.request import Request

from .http_transport import build_opener
from .hardware import sample_hardware
from .admission import AdmissionPolicy, deprecation_warning, validate_host_url
from .capacity import MemoryPressure, sample_memory
from .checkpoint_log import emit_checkpoint, is_checkpoint_enabled
from .local_config import (DEFAULT_CONFIG_PATHS, TIER_ENV, TIERS, add_l1_options, add_local_options, atomic_write,
                           load_verifier_config, resolve_local_paths)
from .redirect import NoRedirect
from . import goldbach
from .overlays import OverlayCache, cached_overlays, overlay_profile, sha256
from .presets import WORKER_PRESETS, apply_preset, preset_names, render_command, stated_options
from .updater import build_upgrade_spec, is_newer_version, normalize_version, perform_upgrade
from .verifier import (RESULT_EXECUTION_FIELDS, RESULT_TIMING_FIELDS, AdmissionProbeError, Verifier, VerifyResult,
                       _sandbox_timeouts, admission_probe, apply_execution_class, compile_lease, lean_overlays,
                       local_toolchain, verification_process_error)
from .verifier_health import MAX_SELFCHECK_INTERVAL, SELFCHECK_INTERVAL, matching_lean_version, valid_interval
from .verifier_inventory import inventory_environment_id, local_environment_id, local_inventory, project_inventory
from .verifier_modules import (BUILD_REF, INVENTORY_FIELDS, MAX_INVENTORY_PARTS, inventory_pages)
from .worker_protocol import JOB_CLASSES, MEMORY_TIERS, worker_identity, worker_job_classes
from .worker_version import WORKER_PROTOCOL, WORKER_VERSION


LOG = logging.getLogger(__name__)
TRANSPORT_ERRORS = (OSError, HTTPException, ValueError)
CERTIFICATE_IO_BUDGET = 60
MAX_RETRY_DELAY = 15
# Leave headroom for the proxy switch within the five-second recovery target.
REPLAY_BUDGET = 4.5
REPLAY_TIMEOUT = 1.5
REPLAY_ATTEMPTS = 9
SELFCHECK_RETRY_MIN = 15
SELFCHECK_RETRY_MAX = 300
ONCE_ADMISSION_RETRIES = 6
ONCE_CLAIM_ATTEMPTS = 4
MAX_HEARTBEAT_BYTES = 8 * 1024 * 1024
HARDWARE_SAMPLE_INTERVAL = 60.0
INVENTORY_HEARTBEAT_TIMEOUT = 30
CERTIFICATE_PROBE_MODULE = "Conjectures.Demo.ProofMeshCertificateProbe"
PROBE_ERROR_BODY_BYTES = 2048
PROBE_HOST_TIMEOUT = 30


def _transient_verifier_error(exc):
    if isinstance(exc, HTTPError):
        return exc.code in (500, 502, 503, 504)
    if isinstance(getattr(exc, "reason", exc), ssl.SSLError):
        return False
    return isinstance(exc, (OSError, HTTPException, json.JSONDecodeError))


def _read_error_body(exc):
    """Read a bounded, decoded error body from an HTTPError; empty when unreadable."""
    try:
        return exc.read(PROBE_ERROR_BODY_BYTES).decode("utf-8", "replace").strip()
    except TRANSPORT_ERRORS:
        return ""


def probe_primitives():
    """Import the in-place admission probe primitives (FEAT-7).

    They live with the execution layer (``verifier.py``) and replace the old
    container-spawning helpers in ``verifier_environment.py``.  Importing them at
    call time keeps a Worker that never advertises ``--admission`` free of the
    compile path's heavier imports.
    """
    from .verifier import compile_probes, verify_toolchain_baseline
    return verify_toolchain_baseline, compile_probes


def probe_imports(probes):
    """Pick the imports for the heavy L2/certificate probes from the policy."""
    candidates = [tuple(modules) for modules in probes.values()]
    return max(candidates, key=len) if candidates else ("Mathlib",)


def probe_source(imports, declaration):
    return "".join(f"import {module}\n" for module in imports) + f"\ntheorem {declaration} : True := by trivial\n"


def environment_identity(verifier):
    """Hash the local Lake tree this Worker compiles against.

    The single-container model has no sibling image, so the identity of the
    execution environment *is* the identity of this workspace.
    """
    return local_environment_id(verifier)


class CertificateSessionTooShort(ValueError):
    def __init__(self, available, required):
        super().__init__(f"a heavy verifier needs more than {required}s of admission time for certificate export "
                         f"and writeback ({available:.1f}s available). Increase Host session_seconds, lower "
                         "worker --l2-timeout, or run the Worker with --tier basic.")


class VerifierWorker:
    def __init__(self, url, *, token=None, worker_id=None, backend=None, project_dir=None, tier="basic",
                 max_concurrency=1, l1_timeout=None, l2_timeout=None, poll_wait=15, heartbeat_interval=15,
                 lean_bin=None, only_own=False, goldbach_repo=None, toolkit_dir=None, auto_update=False,
                 update_source=None, update_cooldown=300, argv=None, upgrader=None, reexec=None,
                 l1_sandbox=None, l1_memory_limit=None, sandbox_external=False, admission=False,
                 classes=None, reserve_short_slot=False, build=None, baseline_policy=None, overlay_cache=None,
                 selfcheck_interval=SELFCHECK_INTERVAL, compile_lock_path=None, memory_tier=None,
                 l1_image=None, l2_image=None, unsafe_host_l1=None):
        if update_source is not None:
            build_upgrade_spec("1.0.0", update_source)
        if not math.isfinite(update_cooldown) or update_cooldown < 0:
            raise ValueError("update cooldown must be finite and nonnegative")
        self.auto_update = auto_update
        self.update_source = update_source
        self.update_cooldown = update_cooldown
        self._argv = list(argv or ())
        self._upgrader = upgrader or perform_upgrade
        self._reexec = reexec or self._restart
        self._dispatch_paused = False
        self._pending_update = None
        self._update_cooldown_until = 0
        self._claim_cooldown_until = 0
        if type(only_own) is not bool:
            raise ValueError("only_own must be boolean")
        self.only_own = only_own
        self.classes = worker_job_classes(JOB_CLASSES if classes is None else classes)
        if type(reserve_short_slot) is not bool:
            raise ValueError("reserve_short_slot must be boolean")
        self.reserve_short_slot = reserve_short_slot
        if tier not in TIERS:
            raise ValueError("worker tier must be basic or heavy")
        self.tier = tier
        if type(sandbox_external) is not bool:
            raise ValueError("sandbox_external must be boolean")
        if unsafe_host_l1 is not None:
            # Renamed to sandbox_external in the single-container model: the outer
            # deployment is what isolates the Worker.  Accepted for one release.
            deprecation_warning("worker:unsafe_host_l1",
                                "unsafe_host_l1 was renamed to sandbox_external; the old spelling is ignored")
            sandbox_external = bool(sandbox_external or unsafe_host_l1)
        if l2_image is not None:
            deprecation_warning("worker:l2_image",
                                "the Worker image is the deployment environment; --l2-image is inert metadata")
        if l1_image is not None:
            deprecation_warning("worker:l1_image",
                                "the Worker image is the deployment environment; --l1-image is inert metadata")
        if type(admission) is not bool:
            raise ValueError("admission must be boolean")
        self.admission = admission
        validate_host_url(url, secure_for="verifier admission" if admission else None)
        if not 0 <= poll_wait <= 30 or not math.isfinite(heartbeat_interval) or heartbeat_interval <= 0:
            raise ValueError("invalid poll wait or heartbeat interval")
        # The Worker image is the sandbox: no image argument and no sibling docker
        # run.  sandbox_external says the surrounding deployment already isolates
        # the process (container or bare-metal VM), so no inner sandbox is added.
        # ``l1_image``/``l2_image`` stay readable metadata for older callers only.
        self.verifier = Verifier(backend=backend, project_dir=project_dir, lean_bin=lean_bin,
                                 l1_sandbox=l1_sandbox, l1_memory_limit=l1_memory_limit,
                                 tier=tier,
                                 l1_image=l1_image, l2_image=l2_image,
                                 require_l1_sandbox=not sandbox_external, unsafe_host_l1=sandbox_external,
                                 toolkit_dir=toolkit_dir, goldbach_repo=goldbach_repo,
                                 max_concurrency=max_concurrency, l1_timeout=l1_timeout, l2_timeout=l2_timeout,
                                 allow_unsafe_host_env=False, compile_lock_path=compile_lock_path)
        # The participant image supports Lean and Mathlib only. Do not advertise
        # unrelated extension modules from the entire Lean toolchain.
        self.participant = os.environ.get("PROOFMESH_PARTICIPANT") == "1"
        self.basic_inventory = self.participant
        self._memory_pressure = MemoryPressure()
        limit = self.verifier.l1_memory_limit.lower()
        limit_bytes = int(limit[:-1]) * (1024**3 if limit.endswith("g") else 1024**2)
        actual_tier = next((tier for tier in reversed(MEMORY_TIERS)
                            if int(tier[:-1]) * 1024**3 <= limit_bytes), None)
        if actual_tier is None:
            if memory_tier is not None:
                raise ValueError("worker memory tier exceeds the configured L1 sandbox memory limit")
            # Sub-8g sandboxes use the entry tier without changing the operator's limit.
            actual_tier = "8g"
        if memory_tier is not None:
            if memory_tier not in MEMORY_TIERS:
                raise ValueError("worker memory tier must be 8g, 16g or 32g")
            if MEMORY_TIERS.index(memory_tier) > MEMORY_TIERS.index(actual_tier):
                raise ValueError("worker memory tier exceeds the configured L1 sandbox memory limit")
        self.memory_tier = memory_tier or actual_tier
        self.baseline_policy = baseline_policy or os.getenv("PROOFMESH_WORKER_BASELINE_POLICY")
        if self.baseline_policy:
            # Fail at startup on a policy that still carries a removed image
            # whitelist instead of retrying the heartbeat forever.
            AdmissionPolicy(self.baseline_policy)
        if not valid_interval(selfcheck_interval) and not (type(selfcheck_interval) in (int, float) and selfcheck_interval == 0):
            raise ValueError("selfcheck_interval must be between 0 and 86400 seconds")
        self.selfcheck_interval = selfcheck_interval if self.verifier.backend == "lean" else 0
        self._selfchecking = False
        self._selfcheck_result = None
        self._selfcheck_reported = None
        self._selfcheck_challenge = None
        self._selfcheck_protocol = False
        self._selfcheck_instance = secrets.token_hex(16)
        self._selfcheck_generation = None
        self._selfcheck_retired = False
        self._shared_drafts_confirmed = False
        self._verification_replay = False
        self._selfcheck_due = 0
        self._selfcheck_retry = SELFCHECK_RETRY_MIN
        self._seen_env_cooldown = None
        self.build_enabled = bool(self.baseline_policy) if build is None else build
        if type(self.build_enabled) is not bool or (self.build_enabled and not self.baseline_policy):
            raise ValueError("module builds require a worker policy")
        if self.participant and not (sandbox_external and tier == "basic" and not admission
                                     and not self.build_enabled and self.selfcheck_interval):
            raise ValueError("participant image requires external sandbox, basic self-checks and no admission or builds")
        if admission and (not token or only_own or self.verifier.backend != "lean"):
            raise ValueError("admission requires a Lean backend, a verifier token and member-scoped claims")
        self.url = url.rstrip("/")
        self.token = token
        self.worker_id = worker_id or "w-" + secrets.token_hex(4)
        worker_identity(self.worker_id, self.verifier.backend)
        # CompileLock only auto-enables for known small hosts. Unknown memory
        # capacity (for example Windows without procfs) does not reduce slots;
        # an explicit compile-lock path remains an intentional single-slot opt-in.
        self.max_concurrency = 1 if self.verifier.compile_lock.enabled else max_concurrency
        if self.verifier.compile_lock.enabled:
            # The host-wide compile lock serialises builds, so the verifier's
            # slot capacity and per-compile thread split must follow the
            # single-slot worker instead of dividing cores by the old limit.
            self.verifier.max_concurrency = 1
        self.poll_wait = poll_wait
        self.heartbeat_interval = heartbeat_interval
        # REF-9: the reported tier plus the admission probes decide coverage.  A
        # basic Worker never advertises L2 (and never claims certificates).
        self.kinds = ["L1", "AXIOMS"] + (["L2"] if self.tier == "heavy" else [])
        self.stop_event = threading.Event()
        self._threads = []
        self._active = 0
        self._in_flight = 0  # Includes long polls that may still return a leased job.
        self._lock = threading.Condition()
        self._heartbeat_lock = threading.Lock()
        self._hardware_lock = threading.Lock()
        self._hardware_sample = None
        self._hardware_sampled_at = float("-inf")
        self._opener = build_opener(NoRedirect)
        self.overlay_cache = Path(overlay_cache or Path.home() / ".cache/proofmesh/overlays").absolute()
        self._grant_lock = threading.Lock()
        self._grant = None
        self._grant_tier = None
        self._claim_ids = threading.local()
        self._renew_grant_at = 0.0
        # DEBT-10: remember probe evidence per (baseline, tier); an unchanged
        # environment renews the grant without recompiling.
        self._probe_lock = threading.Lock()
        self._probe_cache = {}
        self._certificate_session_budget = (
            _sandbox_timeouts(self.verifier.l2_timeout)[2] + CERTIFICATE_IO_BUDGET
        )

    def _request(self, path, payload=None, timeout=10):
        headers = {"Content-Type": "application/json"}
        if self.token:
            headers["Authorization"] = "Bearer " + self.token
        data = None if payload is None else json.dumps(payload).encode()
        req = Request(self.url + "/api/verifiers/" + path, data=data, headers=headers)
        try:
            with self._opener.open(req, timeout=timeout) as response:
                return json.load(response)
        except HTTPError as exc:
            # Keep the Host's own error text: the compatibility probe and operator
            # diagnostics quote it, and it is gone once the connection closes.
            try:
                exc.probe_body = _read_error_body(exc)
            finally:
                exc.close()
            raise

    def _post(self, path, payload, timeout=10):
        return self._request(path, payload, timeout)

    def _post_replayable(self, path, payload, *, wait_seconds=0):
        """Retry a negotiated verifier operation with its original identity."""
        deadline = time.monotonic() + wait_seconds + REPLAY_BUDGET
        for attempt in range(1, REPLAY_ATTEMPTS + 1):
            timeout = min(wait_seconds + REPLAY_TIMEOUT, deadline - time.monotonic())
            if timeout <= 0:
                raise TimeoutError("verification retry budget exhausted")
            try:
                reply = self._post(path, payload, timeout=timeout)
                if not isinstance(reply, dict):
                    raise HTTPException("missing verification response")
                if path == "jobs/claim":
                    if "job" not in reply or (reply["job"] is not None and self._claim_wire_errors(reply["job"])):
                        raise HTTPException("missing verification lease")
                elif reply.get("ok") is not True:
                    raise HTTPException("missing verification acknowledgement")
                return reply
            except TRANSPORT_ERRORS as exc:
                if (not _transient_verifier_error(exc) or attempt == REPLAY_ATTEMPTS
                        or not self._verification_replay):
                    raise
                # The initial, deliberate long poll is not extra retry time.
                # A retry looks up the first grant without waiting for new work.
                now = time.monotonic()
                deadline = min(deadline, now + REPLAY_BUDGET)
                ceiling = min(1.0, 0.25 * 2 ** (attempt - 1))
                delay = random.uniform(ceiling / 2, ceiling)
                if now + delay >= deadline or self.stop_event.wait(delay) or not self._verification_replay:
                    raise
                if wait_seconds:
                    payload = dict(payload, wait_seconds=0)
                    wait_seconds = 0
                LOG.warning("Retrying verifier %s after %s (attempt %d)",
                            path.rsplit("/", 1)[-1], type(exc).__name__, attempt + 1)

    def _claim_session(self):
        if not self.admission:
            return {}, None
        with self._grant_lock:
            now = time.monotonic()
            if self._grant and now < self._renew_grant_at:
                return {"session": self._grant}, self._grant_tier
            # The Host only issues a challenge bound to a registered Worker, and the
            # challenge is what the grant is built on, so prove liveness first.
            self._heartbeat()
            policy = self._request("admission?worker_id=" + quote(self.worker_id, safe="")
                                   + "&tier=" + quote(self.tier, safe=""))
            probes, challenge = self._probe_admission(policy)
            return self._issue_grant(policy, probes, challenge)

    def _probe_admission(self, policy):
        """Prove this Worker's environment before asking the Host for a grant.

        Every grant is preceded by the Host-issued one-time challenge, so a
        Worker cannot assert a tier on its own: it has to compile the Host's
        probe here and return evidence stamped with the nonce the Host just
        issued.  The environment probes below are cached per baseline and tier
        because they are expensive and do not depend on the challenge.
        """
        challenge = self._compile_challenge(policy.get("admission_challenge"))
        key = (policy["baseline_id"], self.tier)
        with self._probe_lock:
            evidence = self._probe_cache.get(key)
            if evidence is None:
                if "probes" in policy:
                    evidence = self._run_environment_probes(policy)
                else:
                    # A policy without a probe table predates the in-place contract;
                    # the Goldbach probe still proves its three default imports.
                    evidence = goldbach.probe(self.verifier, policy["baseline"],
                                              advanced=(self.tier == "heavy"))
                self._probe_cache = {key: evidence}
            return dict(evidence), challenge

    def _compile_challenge(self, challenge):
        """Compile the Host-issued probe in place and stamp it with the issued nonce."""
        if not isinstance(challenge, dict) or "probe" not in challenge:
            return None
        probe = challenge["probe"]
        with admission_probe("challenge"):
            result = self.verifier.verify(probe["source"], f"theorem {probe['declaration']} : True",
                                          allow_sorry=False, audit_target=probe["declaration"],
                                          allowed_imports=set(probe["allowed_imports"]))
        # A failed challenge cannot authorize a grant, so skip the remaining local probes.
        if not result.ok or not result.compiler_checked:
            raise AdmissionProbeError("challenge", resource_limit=result.execution_class == "RESOURCE_LIMIT")
        return dict(challenge_id=challenge["challenge_id"], nonce=challenge["nonce"],
                    source_sha256=probe["source_sha256"], ok=result.ok,
                    compiler_checked=result.compiler_checked,
                    reported_toolchain=local_toolchain(self.verifier))

    def _run_environment_probes(self, policy):
        """Prove the in-place environment: toolchain, Lake manifest and compiles.

        The heavy tier also proves the L2 preflight and the certificate export
        pipeline; the Host derives L2/CERTIFICATE coverage from that evidence
        (REF-9).  No container is started: the Worker already runs inside the
        verifier image.
        """
        verify_toolchain_baseline, compile_probes = probe_primitives()
        with admission_probe("baseline"):
            verify_toolchain_baseline(self.verifier, policy["baseline"])
        probes = compile_probes(self.verifier, policy["probes"])
        if self.tier == "heavy":
            imports = probe_imports(policy["probes"])
            signature = "theorem proofMeshL2Probe : True"
            with admission_probe("L2 preflight"):
                result = self.verifier.preflight(probe_source(imports, "proofMeshL2Probe"), signature,
                                                 allowed_imports=set(imports))
            if not result.ok or not result.compiler_checked:
                raise AdmissionProbeError("L2 preflight", resource_limit=result.execution_class == "RESOURCE_LIMIT")
            module = CERTIFICATE_PROBE_MODULE
            with admission_probe("certificate export"):
                goldbach.certificate(self.verifier, probe_source(imports, module), module, "True", list(imports))
            probes.update(L2=True, CERTIFICATE=True)
        return probes

    def _issue_grant(self, policy, probes, challenge=None):
        self._heartbeat()
        requested_at = time.monotonic()
        budget = self._certificate_session_budget if self.tier == "heavy" else 0
        configured_lifetime = policy.get("session_seconds", math.inf)
        if budget and configured_lifetime <= budget:
            raise CertificateSessionTooShort(configured_lifetime, budget)
        payload = dict(worker_id=self.worker_id, tier=self.tier, baseline_id=policy["baseline_id"], probes=probes)
        if challenge is not None:
            payload["challenge"] = challenge
        grant = self._post("admission", payload)
        lifetime = grant["expires_at"] - grant["server_time"]
        expiry = requested_at + lifetime
        remaining = expiry - time.monotonic()
        if budget and remaining <= budget:
            raise CertificateSessionTooShort(remaining, budget)
        self._renew_grant_at = expiry - max(budget, min(300, lifetime / 3))
        self._grant = grant["session"]
        self._grant_tier = self.tier
        return {"session": self._grant}, self.tier

    def _forget_grant(self, session):
        with self._grant_lock:
            if session and session == self._grant:
                self._grant = None

    def _heartbeat(self, *, start_selfcheck=False):
        with self._heartbeat_lock:
            try:
                self._send_heartbeat(start_selfcheck=start_selfcheck)
            except Exception:
                with self._lock:
                    self._shared_drafts_confirmed = False
                raise

    def _hardware_for_heartbeat(self):
        now = time.monotonic()
        with self._hardware_lock:
            if self._hardware_sample is None or now - self._hardware_sampled_at >= HARDWARE_SAMPLE_INTERVAL:
                try:
                    sample = sample_hardware()
                    # Cache only a complete mapping; malformed probes are retried next heartbeat.
                    if isinstance(sample, dict):
                        self._hardware_sample = sample
                        self._hardware_sampled_at = now
                except (OSError, ValueError, TypeError):
                    LOG.warning("Could not sample worker hardware")
            return self._hardware_sample

    def _heartbeat_inventory(self):
        if not self.basic_inventory:
            try:
                return local_inventory(self.verifier)
            except (OSError, subprocess.SubprocessError, ValueError):
                if not (self.only_own and self.tier == "basic" and self.selfcheck_interval
                        and self.verifier.project_dir and not self.baseline_policy):
                    raise
                # A slow extension scan must not prevent the personal Lean probes.
                # Advertise no extensions for the remainder of this process.
                LOG.warning("Extension scan failed, checking personal Lean and Mathlib only")
                self.basic_inventory = True
        # Use Lake metadata and the installed Mathlib library. Host still
        # challenges both compilers and validates the reported environment.
        metadata = local_inventory(self.verifier, required_modules=())
        library = Path(self.verifier.project_dir) / ".lake/packages/mathlib/.lake/build/lib/lean/Mathlib.olean"
        return dict(metadata, mathlib_available=library.is_file())

    def _send_heartbeat(self, *, start_selfcheck=False):
        hb_started = time.monotonic()
        capabilities = {"kinds": self.kinds, "image_tier": self.tier, "only_own": self.only_own,
                        "classes": list(self.classes), "reserve_short_slot": self.reserve_short_slot,
                        "build": self.build_enabled}
        if self.participant and not self.only_own:
            capabilities["participant_shared_drafts"] = True
        hardware = self._hardware_for_heartbeat()
        if hardware is not None:
            capabilities["hardware"] = hardware
        if self.selfcheck_interval:
            with self._lock:
                result = self._selfcheck_result
            if start_selfcheck:
                capabilities["selfcheck_start"] = True
            capabilities["selfcheck"] = {"interval_seconds": self.selfcheck_interval, "result": result}
            capabilities["selfcheck_sandbox"] = self.verifier.active_sandbox
            capabilities["selfcheck_instance"] = self._selfcheck_instance
        memory_pressure = None
        if self.verifier.backend == "lean":
            memory_pressure = self._memory_pressure.status()
            capabilities["memory_pressure"] = memory_pressure
        policy = AdmissionPolicy(self.baseline_policy) if self.baseline_policy else None
        if self.verifier.backend == "mock":
            capabilities["mock_static_imports"] = True
        else:
            try:
                inventory = self._heartbeat_inventory()
                capabilities.update(inventory)
                capabilities["local_environment_id"] = inventory_environment_id(inventory)
                if self.tier == "heavy":
                    # The single-container model has one local inventory.  The L2
                    # fields mirror it so the current pool matching keeps working;
                    # REF-9 cleanup can collapse them later.
                    capabilities["l2_modules"] = inventory.get("modules", [])
                    capabilities["l2_module_builds"] = inventory.get("module_builds", [])
                    if self.selfcheck_interval:
                        capabilities["selfcheck_l2_toolchain"] = inventory.get("toolchain")
                        capabilities["selfcheck_l2_mathlib_rev"] = inventory.get("mathlib_rev")
                        capabilities["selfcheck_l2_mathlib_available"] = bool(inventory.get("mathlib_available"))
            except (OSError, subprocess.SubprocessError, ValueError):
                LOG.warning("Could not scan the verifier project for extension modules")
        if policy is not None:
            capabilities["modules_baseline_id"] = policy.baseline_id
            if self.tier == "heavy":
                capabilities["l2_modules_baseline_id"] = policy.baseline_id
        profiles = {}
        if self.verifier.backend == "lean":
            profile = overlay_profile(capabilities.get("toolchain"), capabilities.get("mathlib_rev"))
            if profile:
                profiles.update(L1=profile, AXIOMS=profile)
                if self.tier == "heavy":
                    profiles["L2"] = profile
        if self.admission and self.tier == "heavy":
            capabilities["certificate_modules"] = list(capabilities.get("modules", []))
            capabilities["certificate_module_builds"] = list(capabilities.get("module_builds", []))
            if self.selfcheck_interval:
                capabilities["selfcheck_certificate"] = True
            if profiles.get("L1"):
                capabilities["certificate_overlays"] = True
        capabilities["overlay_profiles"] = profiles
        if profiles:
            capabilities["cached_overlays"] = cached_overlays(self.overlay_cache)
        capabilities["protocol_version"] = WORKER_PROTOCOL
        capabilities["worker_build_version"] = WORKER_VERSION
        capabilities["self_update"] = bool(self.auto_update)
        # Reserve room for the largest valid active count before taking the final snapshot.
        payload = dict(worker_id=self.worker_id, backend=self.verifier.backend, max_concurrency=self.max_concurrency,
                       active_jobs=self.max_concurrency, worker_version=WORKER_VERSION, capabilities=capabilities,
                       memory_tier=self.memory_tier,
                       available_memory_bytes=(memory_pressure or {}).get("available_bytes"))
        inventories = {field: capabilities[field] for field in INVENTORY_FIELDS if field in capabilities}
        capabilities.update({field: [] for field in inventories})
        batch = dict(id=secrets.token_hex(16), index=MAX_INVENTORY_PARTS, total=MAX_INVENTORY_PARTS)
        capabilities["inventory_batch"] = batch
        budget = MAX_HEARTBEAT_BYTES - len(json.dumps(payload).encode())
        pages = list(inventory_pages(inventories, budget))
        if len(pages) > MAX_INVENTORY_PARTS:
            raise ValueError("verifier module inventory exceeds the batch limit")
        if len(pages) == 1:
            del capabilities["inventory_batch"]
        batch["total"] = len(pages)
        paged_stalled = False
        for index, page in enumerate(pages):
            batch["index"] = index
            capabilities.update(page)
            with self._lock:
                payload["active_jobs"] = self._active
            if len(pages) > 1:
                response = self._post("heartbeat", payload, timeout=INVENTORY_HEARTBEAT_TIMEOUT)
            elif self._verification_replay and not start_selfcheck:
                response = self._post_replayable("heartbeat", payload)
            else:
                response = self._post("heartbeat", payload)
            response = response or {}
            if response.get("selfcheck_retired"):
                break
            if index + 1 < len(pages) and response.get("inventory_batch") != batch["id"]:
                LOG.warning("Host needs an upgrade to receive the complete verifier module inventory")
                paged_stalled = True
                break
        if is_checkpoint_enabled():
            hb_flags = []
            if self.verifier.backend == "lean" and not inventories.get("module_builds"):
                hb_flags.append("module_builds_empty_container")
            if (memory_pressure or {}).get("paused"):
                hb_flags.append("memory_pressure_paused")
            if paged_stalled:
                hb_flags.append("paged_inventory_stalled")
            emit_checkpoint(
                service="pm-worker",
                layer="worker",
                flow="verifier_queue",
                stage="worker.heartbeat.send",
                outcome="ok",
                elapsed_ms=(time.monotonic() - hb_started) * 1000.0,
                worker_id=self.worker_id,
                anomaly_flags=hb_flags,
                detail={
                    "backend": self.verifier.backend,
                    "tier": self.tier,
                    "pages": len(pages),
                    "active_jobs": payload["active_jobs"],
                    "max_concurrency": self.max_concurrency,
                    "health_status": response.get("health_status"),
                    "module_builds_count": len(inventories.get("module_builds") or ()),
                },
            )
        with self._lock:
            if self.selfcheck_interval and response.get("selfcheck_retired"):
                self._selfcheck_retired = True
            elif self.selfcheck_interval and index + 1 == len(pages):
                previous = self._selfcheck_challenge
                generation = response.get("selfcheck_generation")
                if "selfcheck_confirmed" in response and self._selfcheck_reported is not None and (
                        response["selfcheck_confirmed"] != self._selfcheck_reported
                        and not response.get("selfcheck_accepted")):
                    self._selfcheck_due = 0
                self._selfcheck_generation = generation
                self._selfcheck_protocol = "selfcheck_challenge" in response
                self._selfcheck_challenge = response.get("selfcheck_challenge")
                if previous and self._selfcheck_challenge and previous["environments"] != self._selfcheck_challenge["environments"]:
                    self._selfcheck_due = 0
                if result is not None and (not self._selfcheck_protocol
                                           or response.get("selfcheck_accepted") == result["id"]):
                    self._selfcheck_reported = result["id"]
            self._shared_drafts_confirmed = not paged_stalled and response.get("participant_shared_drafts") is True
            self._verification_replay = not paged_stalled and response.get("verification_replay") is True
            feed = response.get("broadcasts", {})
            self._dispatch_paused = feed.get("schedule", {}).get("mode") == "pause"
            self._lock.notify_all()
        # Participant containers signal readiness only after an authenticated,
        # complete heartbeat. Direct installations need no readiness file.
        if os.environ.get("PROOFMESH_CONTAINER_READINESS") == "1":
            marker = Path("/tmp/proofmesh-heartbeat")
            checked = self._selfcheck_result
            ready = (not self.participant or (
                (self.only_own or self._shared_drafts_confirmed)
                and checked and self._selfcheck_reported == checked["id"]
                and {"L1", "L1_MATHLIB"} <= checked["checks"].keys()
                and self._selfcheck_passed() and response.get("health_status") == "HEALTHY"
                and (response.get("selfcheck_accepted") == checked["id"]
                     or response.get("selfcheck_confirmed") == checked["id"])
                and not self._dispatch_paused and not memory_pressure["paused"]))
            if self._selfcheck_retired or paged_stalled or not ready:
                marker.unlink(missing_ok=True)
            else:
                marker.touch()
        if (self.auto_update and isinstance(response, dict) and response.get("update_available") is True
                and is_newer_version(WORKER_VERSION, response.get("host_version"))):
            with self._lock:
                if time.monotonic() >= self._update_cooldown_until:
                    self._pending_update = normalize_version(response["host_version"])

    def _restart(self):
        command = [sys.executable, "-m", "proofmesh.worker", *self._argv]
        # Keep the original cwd for relative CLI paths, but import the verified
        # installation even if the worker was started from an older checkout.
        if os.name == "nt":
            env = dict(os.environ, PYTHONSAFEPATH="1")
            env.pop("PYTHONPATH", None)
            subprocess.Popen(command, env=env)
        else:
            os.environ["PYTHONSAFEPATH"] = "1"
            os.environ.pop("PYTHONPATH", None)
            os.execv(sys.executable, command)

    def _drain_and_upgrade(self):
        with self._lock:
            target = self._pending_update
            if not target:
                return
            # Continue regular heartbeats during long compiles.
            self._lock.wait_for(lambda: not (self._in_flight or self._selfchecking) or self.stop_event.is_set(),
                                timeout=self.heartbeat_interval)
            if self._in_flight or self._selfchecking or self.stop_event.is_set():
                return
        try:
            result = self._upgrader(target, source=self.update_source)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            result = {"ok": False, "error": str(exc)}
        if not result["ok"]:
            LOG.warning("Upgrade to %s failed: %s", target, result.get("error"))
            with self._lock:
                self._update_cooldown_until = time.monotonic() + self.update_cooldown
                self._pending_update = None
                self._lock.notify_all()
            return
        with self._lock:
            if self.stop_event.is_set():
                return
            self.stop_event.set()
            self._lock.notify_all()
        for thread in self._threads:
            if thread is not threading.current_thread():
                thread.join()
        self._reexec()

    def _keep_lease(self, done, lease_lost, path, ownership, ttl):
        while not done.wait(ttl / 3):
            try:
                if path.startswith("jobs/") and self._verification_replay:
                    self._post_replayable(path + "/heartbeat", ownership)
                else:
                    self._post(path + "/heartbeat", ownership)
            except TRANSPORT_ERRORS as exc:
                if isinstance(exc, HTTPError) and exc.code in (403, 404, 409):
                    lease_lost.set()
                    return
                LOG.warning("Job heartbeat failed (%s)", type(exc).__name__)

    @lru_cache(maxsize=16)
    def _fetch_overlay(self, ref):
        headers = {"Authorization": "Bearer " + self.token} if self.token else {}
        request = Request(self.url + "/api/modules/" + quote(ref, safe="@"), headers=headers)
        with self._opener.open(request, timeout=30) as response:
            data = response.read(16 * 1024 * 1024 + 1)
        if len(data) > 16 * 1024 * 1024:
            raise ValueError("overlay response is too large")
        return json.loads(data)

    def _job_overlays(self, job, stack, *, certificate=False):
        if required := job.get("required_modules"):
            # In-place execution: the audited builds must exist in the same local
            # Lake tree the Worker compiles with; there is no image to compare.
            inventory = project_inventory(self.verifier.project_dir, verifier=self.verifier)
            if not set(required) <= set(inventory.get("module_builds", ())):
                raise ValueError("verifier dependency missing: local module builds differ from the audited builds")
            return [], environment_identity(self.verifier)
        profile = job.get("overlay_profile")
        if profile is None:
            return [], None
        l2 = job["kind"] == "L2"
        required_builds = {item for item in job["required_imports"] if "@" in item}
        if any(not BUILD_REF.fullmatch(item) for item in required_builds):
            raise ValueError("invalid pinned static extension build")
        names = sorted(item.partition("@")[0] for item in required_builds)
        inventory = project_inventory(self.verifier.project_dir, verifier=self.verifier, required_modules=names)
        if overlay_profile(inventory.get("toolchain"), inventory.get("mathlib_rev")) != profile:
            raise ValueError("verifier toolchain or Mathlib revision changed since the last heartbeat")
        missing = required_builds.difference(inventory.get("module_builds", ()))
        if missing:
            raise ValueError("static extension build differs from the audited build: " + ", ".join(sorted(missing)))
        refs = job["overlay_modules"]
        if not refs:
            return [], None
        project = Path(self.verifier.project_dir or ".").resolve()
        cache_root = self.overlay_cache.resolve()
        if cache_root.is_relative_to(project) or project.is_relative_to(cache_root):
            raise ValueError("overlay cache must be separate from the base Lean project")
        cache = OverlayCache(self.overlay_cache)
        runtime = [platform.system(), platform.machine()]
        if job["required_imports"]:
            private_build = stack.enter_context(tempfile.TemporaryDirectory(dir=cache.root))
            cache = OverlayCache(private_build)
        runtime.extend([str(project), str(self.verifier.lean_bin)])
        manifest = project / "lake-manifest.json"
        if manifest.is_file():
            runtime.append(sha256(manifest.read_bytes()))
        paths = cache.prepare(refs, profile, runtime, self._fetch_overlay,
                              partial(self.verifier.compile_overlay, l2=l2, image_id=None), required_builds=required_builds)
        return paths, environment_identity(self.verifier)

    def _execute(self, job):
        with ExitStack() as stack:
            if job["backend"] == "lean":
                stack.enter_context(self.verifier.workspace_reader())
            paths, image_id = self._job_overlays(job, stack)
            stack.enter_context(lean_overlays(paths, image_id))
            fingerprint = job.get("environment_fingerprint")
            confirmed = None
            if job["backend"] == "mock":
                confirmed = fingerprint if fingerprint == {"backend": "mock"} else None
            elif fingerprint and not ({"image", "image_id"} & fingerprint.keys()):
                try:
                    inventory = local_inventory(self.verifier)
                except (OSError, ValueError, subprocess.SubprocessError):
                    inventory = None
                if inventory:
                    actual = dict(toolchain=inventory.get("toolchain"), baseline_id=job["baseline_id"],
                                  module_builds=sorted(fingerprint.get("module_builds", [])))
                    if (actual != fingerprint
                            or not set(actual["module_builds"]) <= set(inventory.get("module_builds", []))):
                        raise ValueError("verifier execution environment differs from the lease-bound fingerprint")
                    confirmed = fingerprint
            job["_environment_confirmed"] = confirmed
            return self._verify_job(job)
    def _verify_job(self, job):
        imports = job["allowed_imports"]
        if job["kind"] == "AXIOMS":
            return self.verifier.check_axioms(job["source"], job["audit_target"], allowed_imports=imports)
        kwargs = dict(target_module=job["target_module"], allowed_imports=imports)
        if job["kind"] == "L2":
            return self.verifier.preflight(job["source"], job["expected_signature"], **kwargs)
        return self.verifier.verify(job["source"], job["expected_signature"], allow_sorry=job["allow_sorry"],
                                    audit_target=job.get("audit_target"), **kwargs)

    @staticmethod
    def _job_wire_errors(job):
        """Return missing or malformed fields before any compiler work starts.

        The Rust queue is versioned independently from the Python Worker.  A
        partially upgraded Host must therefore produce a retryable transport
        receipt, rather than letting a direct ``job[...]`` lookup kill a slot
        thread.  Presence is checked separately from optional values: a
        present ``target_module`` or ``expected_signature`` may legitimately be
        ``None`` for jobs whose audit target supplies the frozen declaration.
        """
        if not isinstance(job, dict):
            return ["job must be an object"]

        errors = []
        required = ["kind", "backend", "source", "allowed_imports"]
        kind = job.get("kind")
        if kind in ("L1", "L2"):
            required.extend(("target_module", "expected_signature"))
        if kind == "L1":
            required.append("allow_sorry")
        elif kind == "AXIOMS":
            required.append("audit_target")
        for field in required:
            if field not in job:
                errors.append(field)

        if kind not in ("L1", "L2", "AXIOMS"):
            errors.append("kind")
        if "backend" in job and job["backend"] not in ("lean", "mock"):
            errors.append("backend (must be lean or mock)")
        if "source" in job and not isinstance(job["source"], str):
            errors.append("source (must be text)")
        if "allowed_imports" in job:
            if not isinstance(job["allowed_imports"], (list, tuple, set)):
                errors.append("allowed_imports (must be a list)")
            elif any(not isinstance(item, str) for item in job["allowed_imports"]):
                errors.append("allowed_imports (must contain only strings)")
        for field in ("target_module", "expected_signature"):
            if field in job and job[field] is not None and not isinstance(job[field], str):
                errors.append(f"{field} (must be text or null)")
        if kind == "L1" and "allow_sorry" in job and type(job["allow_sorry"]) is not bool:
            errors.append("allow_sorry (must be boolean)")
        if kind == "AXIOMS" and "audit_target" in job and (
                not isinstance(job["audit_target"], str) or not job["audit_target"].strip()):
            errors.append("audit_target (must be a non-empty string)")
        remaining = job.get("remaining_seconds")
        if remaining is not None and (type(remaining) not in (int, float)
                                      or not 0 <= remaining <= threading.TIMEOUT_MAX):
            errors.append("remaining_seconds (must be a non-negative, supported timeout or null)")

        fingerprint = job.get("environment_fingerprint")
        if fingerprint is not None and not isinstance(fingerprint, dict):
            errors.append("environment_fingerprint (must be an object or null)")
        elif (isinstance(fingerprint, dict) and fingerprint and job.get("backend") == "lean"
              and not ({"image", "image_id"} & fingerprint.keys())):
            baseline_id = job.get("baseline_id")
            if not isinstance(baseline_id, str) or not baseline_id:
                errors.append("baseline_id (required for local environment fingerprint)")
            module_builds = fingerprint.get("module_builds", [])
            if (not isinstance(module_builds, (list, tuple, set))
                    or any(not isinstance(item, str) for item in module_builds)):
                errors.append("environment_fingerprint.module_builds (must contain only strings)")

        # Validate every supplied extension list, even without a profile:
        # ``required_modules`` is consumed before the profile check.  A profile
        # also requires all lists so an old Host cannot silently omit its pins.
        for field in ("overlay_modules", "required_imports", "required_modules"):
            if field not in job:
                if job.get("overlay_profile") is not None:
                    errors.append(field)
            elif not isinstance(job[field], (list, tuple, set)):
                errors.append(f"{field} (must be a list)")
            elif any(not isinstance(item, str) for item in job[field]):
                errors.append(f"{field} (must contain only strings)")
        return list(dict.fromkeys(errors))

    @staticmethod
    def _claim_wire_errors(job, *, certificate=False, build=False):
        """Check ownership before logging, constructing paths, or starting a lease."""
        if not isinstance(job, dict):
            return ["job must be an object"]
        errors = []
        identity = "task_id" if certificate else ("build_key" if build else "job_id")
        if not isinstance(job.get(identity), str) or not job[identity].strip():
            errors.append(identity + " (must be a non-empty string)")
        for field in ("lease_epoch", "merge_version") if certificate else ("lease_epoch",):
            if type(job.get(field)) is not int or job[field] < 0:
                errors.append(field + " (must be a non-negative integer)")
        ttl = job.get("lease_ttl")
        # The bound also excludes NaN/infinity and avoids overflowing Event.wait.
        if type(ttl) not in (int, float) or not 0 < ttl <= threading.TIMEOUT_MAX:
            errors.append("lease_ttl (must be a positive, supported timeout)")
        return errors

    def _wire_failure(self, errors):
        detail = ", ".join(errors)
        result = VerifyResult.failure(
            self.verifier.backend,
            "verification job missing or malformed required field(s): " + detail,
        )
        result.execution_class = "TRANSPORT"
        result.retryable = True
        result.counts_toward_job_outcome = False
        result.suggested_action = "Retry after the Host sends a complete verification job."
        result.failure_stage = "wire"
        result.failure_source = "worker"
        return result

    def _check_compiler(self, path, environment, identity=None):
        start = time.monotonic()
        l2 = path == "L2"
        lean_version = None
        try:
            # The plan names the workspace the Host planned the probe for. If the
            # local inventory changed since the last heartbeat, do not pretend the
            # measurement came from that environment.
            planned = environment.get("environment_id") if environment else None
            if planned is not None and identity != planned:
                raise ValueError("verifier environment changed during the probe round")
            imports = environment["imports"] if environment else ["Lean"]
            errors, compiled, lean_version = self.verifier.check_environment(
                l2=l2, image_id=None, imports=imports, personal=self.basic_inventory)
            ok = compiled and not errors and lean_version is not None
            if ok and not matching_lean_version(lean_version, environment["toolchain"] if environment else None):
                errors = ["Resolved Lean version does not match the verifier toolchain"]
                ok = False
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            errors, ok = [str(exc)], False
        execution_class = None
        if not ok:
            failure = apply_execution_class(VerifyResult.failure("docker" if l2 else "lean", "\n".join(errors)))
            execution_class = failure.execution_class
        return dict(ok=ok, execution_class=execution_class, duration_ms=round((time.monotonic()-start)*1000),
                    # The Host verifies the probe came from the advertised workspace and
                    # that the resolved Lean build matches the approved toolchain.
                    local_environment_id=identity, lean_version=lean_version,
                    reported_toolchain=local_toolchain(self.verifier))

    def _run_selfcheck(self):
        self._heartbeat(start_selfcheck=True)
        with self._lock:
            if self._selfcheck_retired:
                return
            challenge = self._selfcheck_challenge
        if challenge:
            environments = challenge["environments"]
        else:
            environments = {"L1": None}
            if self.tier == "heavy":
                environments["L2"] = None
        # One inventory scan per round; every probe is stamped with the same identity.
        with self.verifier.workspace_reader():
            try:
                identity = (inventory_environment_id(self._heartbeat_inventory()) if self.basic_inventory
                            else environment_identity(self.verifier))
            except (OSError, ValueError, subprocess.SubprocessError):
                identity = None
            checks = {path: self._check_compiler(path, environment, identity)
                      for path, environment in environments.items()}
        with self._lock:
            self._selfcheck_result = dict(id=challenge["id"] if challenge else uuid.uuid4().hex, checks=checks)
        self._heartbeat()
        with self._lock:
            ok = self._selfcheck_passed() and self._selfcheck_reported == self._selfcheck_result["id"]
            delay = random.uniform(.9, 1) * self.selfcheck_interval if ok else self._selfcheck_retry
            self._selfcheck_due = time.monotonic() + delay
            self._selfcheck_retry = SELFCHECK_RETRY_MIN if ok else min(SELFCHECK_RETRY_MAX, self._selfcheck_retry * 2)
        if not ok:
            LOG.warning("Verifier self-check failed or awaiting acceptance: %s",
                        {path: check["execution_class"] for path, check in checks.items()})

    def _selfcheck_passed(self):
        return self._selfcheck_result is not None and all(
            check["ok"] for check in self._selfcheck_result["checks"].values())

    def _claims_blocked(self):
        # Read these flags while holding _lock, including after probe heartbeats.
        return (self._pending_update or self.stop_event.is_set()
                or self._dispatch_paused or self._selfcheck_retired)

    def run_once(self, wait_seconds=0):
        with self._lock:
            if self._claims_blocked() or self._selfchecking:
                return False
            probe = self.selfcheck_interval and time.monotonic() >= self._selfcheck_due
            if probe:
                # Stop refilling free slots once a probe is due. A long poll
                # can still return a lease before it appears in _active.
                if self._in_flight or self._active:
                    return False
                self._selfchecking = True
            elif self.selfcheck_interval and self._selfcheck_reported is None:
                return False
            self._in_flight += 1
        try:
            with self.verifier.compile_lock.slot(blocking=False) as available:
                if not available or (self.verifier.backend == "lean" and self._memory_pressure.status()["paused"]):
                    return False
                if probe:
                    try:
                        self._run_selfcheck()
                    finally:
                        with self._lock:
                            self._selfchecking = False
                            probe = False
                            self._lock.notify_all()
                    with self._lock:
                        if self._claims_blocked() or self._selfcheck_reported is None:
                            return False
                # Keep the shared slot available to local compilers between polls.
                if self.verifier.compile_lock.enabled:
                    wait_seconds = min(1, wait_seconds)
                return self._claim_and_execute(wait_seconds)
        finally:
            with self._lock:
                if probe:
                    self._selfchecking = False
                self._in_flight -= 1
                self._lock.notify_all()

    def _claim_and_execute(self, wait_seconds):
        with self._lock:
            if self._selfcheck_retired:
                return False
            generation = {"instance_id": self._selfcheck_instance} if self._selfcheck_generation is not None else {}
        claim_id = getattr(self._claim_ids, "value", None)
        grant, tier = self._claim_session()
        if grant is None:
            return False
        kinds = self.kinds
        certificate_allowed = True
        build_allowed = self.build_enabled
        if self.selfcheck_interval and not self._selfcheck_protocol:
            with self._lock:
                checks = self._selfcheck_result["checks"] if self._selfcheck_result else {}
            kinds = [kind for kind in kinds if checks.get("L2" if kind == "L2" else "L1", {}).get("ok")]
            certificate_allowed = checks.get("L1", {}).get("ok", False)
            build_allowed = build_allowed and certificate_allowed
        certificate_job = False
        build_job = False
        job = None
        claim_started = time.monotonic()
        try:
            if tier == "heavy" and claim_id is None and certificate_allowed:
                response = self._post("certificates/claim", dict(worker_id=self.worker_id, **grant, **generation))
                if not isinstance(response, dict) or "job" not in response:
                    LOG.warning("Ignoring malformed certificate claim response")
                    return False
                job = response["job"]
                certificate_job = job is not None
                wait_seconds = min(wait_seconds, 5)
            if job is None and build_allowed and claim_id is None:
                response = self._post("builds/claim", dict(worker_id=self.worker_id, backend=self.verifier.backend,
                                                               wait_seconds=0, **generation), timeout=10)
                if not isinstance(response, dict) or "build" not in response:
                    LOG.warning("Ignoring malformed build claim response")
                    return False
                job = response["build"]
                build_job = job is not None
            if job is None:
                if not kinds:
                    return False
                # Older Hosts can treat a trusted participant as an authoritative
                # worker. Readiness alone does not prevent this claim.
                with self._lock:
                    if self.participant and not self.only_own and not self._shared_drafts_confirmed:
                        return False
                if claim_id is None:
                    claim_id = uuid.uuid4().hex
                    self._claim_ids.value = claim_id
                body = dict(worker_id=self.worker_id, backend=self.verifier.backend, kinds=kinds,
                            classes=list(self.classes), wait_seconds=wait_seconds, only_own=self.only_own,
                            claim_id=claim_id, **grant, **generation)
                if self._verification_replay:
                    response = self._post_replayable("jobs/claim", body, wait_seconds=wait_seconds)
                else:
                    response = self._post("jobs/claim", body, timeout=wait_seconds + 10)
                if not isinstance(response, dict) or "job" not in response:
                    self._claim_ids.value = None
                    LOG.warning("Ignoring malformed verification claim response")
                    return False
                job = response["job"]
                until = response.get("cooldown_until")
                with self._lock:
                    if response.get("selfcheck_retired"):
                        self._selfcheck_retired = True
                    if response.get("health_status") in ("SELFCHECK_PENDING", "SELFCHECK_STALE"):
                        self._selfcheck_due = 0
                    if type(until) in (int, float) and math.isfinite(until) and job is None:
                        self._claim_cooldown_until = max(self._claim_cooldown_until, until)
                    elif job is not None:
                        self._claim_cooldown_until = 0
                if self.selfcheck_interval and response.get("cooldown_reason") in ("ENV_FAULT_STREAK", "ENV_FAULT_RATIO"):
                    with self._lock:
                        if until != self._seen_env_cooldown and self._selfcheck_passed():
                            self._seen_env_cooldown = until
                            self._selfcheck_due = 0
        except HTTPError as exc:
            if 400 <= exc.code < 500:
                self._claim_ids.value = None
            if exc.code == 403:
                self._forget_grant(grant.get("session"))
            raise
        self._claim_ids.value = None
        if job is None:
            return False
        queue_kind = "certificate" if certificate_job else ("module_build" if build_job else "verification")
        if errors := self._claim_wire_errors(job, certificate=certificate_job, build=build_job):
            # Without usable ownership no receipt or heartbeat can be addressed
            # safely. Let the Host reclaim its lease and keep this slot alive.
            LOG.warning("Ignoring malformed %s claim: %s", queue_kind, ", ".join(errors))
            return False
        if is_checkpoint_enabled():
            wire_flags = []
            if certificate_job and not job.get("source"):
                wire_flags.append("wire_missing_required_key")
            elif not build_job and not certificate_job and "lease_ttl" not in job:
                wire_flags.append("wire_missing_required_key")
            emit_checkpoint(
                service="pm-worker",
                layer="worker",
                flow="verifier_queue",
                stage="worker.slot.claim",
                outcome="ok",
                elapsed_ms=(time.monotonic() - claim_started) * 1000.0,
                worker_id=self.worker_id,
                job_id=job.get("job_id") or job.get("build_key"),
                task_id=job.get("task_id"),
                node_id=job.get("node_id"),
                claim_id=claim_id,
                lease_epoch=job.get("lease_epoch"),
                before_state="QUEUED",
                after_state="RUNNING",
                anomaly_flags=wire_flags,
                detail={
                    "queue": queue_kind,
                    "kind": job.get("kind"),
                    "lease_ttl": job.get("lease_ttl"),
                },
            )
        ownership = dict(worker_id=self.worker_id, lease_epoch=job["lease_epoch"], **grant)
        if certificate_job:
            path = "certificates/" + quote(job["task_id"], safe="")
            ownership["merge_version"] = job["merge_version"]
        elif build_job:
            path = "builds/" + quote(job["build_key"], safe="")
            ownership.pop("session", None)
            ownership.pop("tier", None)
        else:
            path = "jobs/" + quote(job["job_id"], safe="")
        done = threading.Event()
        lease_lost = threading.Event()
        keeper = threading.Thread(target=self._keep_lease, args=(done, lease_lost, path, ownership, job["lease_ttl"]),
                                  name="proofmesh-job-lease")

        with self._lock:
            self._active += 1
        exec_started = time.monotonic()
        keeper.start()
        try:
            if build_job:
                completion = self._module_build_result(job, lease_lost)
            elif certificate_job:
                completion = self._certificate_result(job, lease_lost)
            else:
                completion = self._verification_result(job, lease_lost)
            if lease_lost.is_set():
                if is_checkpoint_enabled():
                    emit_checkpoint(
                        service="pm-worker",
                        layer="worker",
                        flow="verifier_queue",
                        stage="worker.slot.complete",
                        outcome="conflict",
                        elapsed_ms=(time.monotonic() - exec_started) * 1000.0,
                        worker_id=self.worker_id,
                        job_id=job.get("job_id") or job.get("build_key"),
                        task_id=job.get("task_id"),
                        node_id=job.get("node_id"),
                        lease_epoch=job.get("lease_epoch"),
                        before_state="RUNNING",
                        after_state="LEASE_LOST",
                        anomaly_flags=["lease_lost_mid_compile"],
                        detail={"queue": queue_kind},
                    )
                return False
            replay = queue_kind == "verification" and self._verification_replay
            submit = self._post_replayable if replay else self._post
            for delay in ((None,) if replay else (1, 2, None)):
                try:
                    submit(path + "/complete", dict(**ownership, **completion))
                    if is_checkpoint_enabled():
                        res_obj = completion.get("result") if isinstance(completion.get("result"), dict) else {}
                        ok_val = completion.get("ok") if "ok" in completion else (
                            res_obj.get("ok", "error" not in completion)
                        )
                        emit_checkpoint(
                            service="pm-worker",
                            layer="worker",
                            flow="verifier_queue",
                            stage="worker.slot.complete",
                            outcome="ok" if ok_val else "error",
                            elapsed_ms=(time.monotonic() - exec_started) * 1000.0,
                            worker_id=self.worker_id,
                            job_id=job.get("job_id") or job.get("build_key"),
                            task_id=job.get("task_id"),
                            node_id=job.get("node_id"),
                            lease_epoch=job.get("lease_epoch"),
                            before_state="RUNNING",
                            after_state="DONE" if ok_val else "FAILED",
                            detail={
                                "queue": queue_kind,
                                "ok": bool(ok_val),
                                "execution_class": res_obj.get("execution_class"),
                            },
                        )
                    return True
                except TRANSPORT_ERRORS as exc:
                    if isinstance(exc, HTTPError) and 400 <= exc.code < 500:
                        if is_checkpoint_enabled():
                            emit_checkpoint(
                                service="pm-worker",
                                layer="worker",
                                flow="verifier_queue",
                                stage="worker.slot.complete",
                                outcome="conflict" if exc.code == 409 else "error",
                                elapsed_ms=(time.monotonic() - exec_started) * 1000.0,
                                worker_id=self.worker_id,
                                job_id=job.get("job_id") or job.get("build_key"),
                                task_id=job.get("task_id"),
                                node_id=job.get("node_id"),
                                lease_epoch=job.get("lease_epoch"),
                                error_code=f"HTTP_{exc.code}",
                                anomaly_flags=["complete_409_conflict"] if exc.code == 409 else [],
                                detail={"queue": queue_kind, "http_status": exc.code},
                            )
                        raise
                    if delay is None or self.stop_event.wait(delay):
                        raise
        finally:
            done.set()
            keeper.join()
            with self._lock:
                self._active -= 1

    def _module_build_result(self, job, lease_lost=None):
        try:
            policy = AdmissionPolicy(self.baseline_policy)
            if job["baseline_id"] != policy.baseline_id:
                raise ValueError("module build does not match the configured worker baseline")
            # The single-container model publishes into the local Lake tree; the
            # old docker-commit image path belongs to DEL-19.
            with ExitStack() as stack:
                if lease_lost is not None:
                    stack.enter_context(compile_lease(lease_lost, job.get("remaining_seconds")))
                self.verifier.build_module(job["module"], job.get("image"), policy.baseline)
            with self._lock:
                self._selfcheck_result = None
                self._selfcheck_due = 0
            self._heartbeat()
            return {"ok": True, "diagnostic": ""}
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            return {"ok": False, "diagnostic": (str(exc) or type(exc).__name__).encode()[:8192].decode(errors="ignore")}

    def _verification_result(self, job, lease_lost=None):
        if errors := self._job_wire_errors(job):
            result = self._wire_failure(errors)
            is_wire_object = isinstance(job, dict)
            payload = result.receipt(provenance=(
                is_wire_object and job.get("supports_failure_provenance", False)
            ))
            if not is_wire_object or not job.get("supports_phase_timings"):
                for field in RESULT_TIMING_FIELDS:
                    del payload[field]
            if not is_wire_object or not job.get("supports_execution_classes"):
                for field in RESULT_EXECUTION_FIELDS:
                    payload.pop(field, None)
            return {"result": payload, "environment_fingerprint": None,
                    "environment_verified": False}
        memory = sample_memory() if self.verifier.backend == "lean" else None
        confirmed = None
        try:
            with ExitStack() as stack:
                if lease_lost is not None:
                    stack.enter_context(compile_lease(lease_lost, job.get("remaining_seconds")))
                result = self._execute(job)
            confirmed = job.get("_environment_confirmed")
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            backend = "docker" if job["kind"] == "L2" else self.verifier.backend
            if isinstance(exc, ValueError):
                result = VerifyResult.failure(backend, str(exc))
            else:
                # Setup and overlay launches can fail before Verifier._check.
                result = apply_execution_class(VerifyResult.failure(backend, verification_process_error(exc)))
        if memory is not None:
            result.resource_limits = dict(result.resource_limits or {}, memory_pressure=memory.evidence(sample_memory()))
        payload = result.receipt(provenance=job.get("supports_failure_provenance", False))
        if not job.get("supports_phase_timings"):
            # Older hosts require exactly their original VerifyResult fields.
            for field in RESULT_TIMING_FIELDS:
                del payload[field]
        if not job.get("supports_execution_classes"):
            for field in RESULT_EXECUTION_FIELDS:
                payload.pop(field, None)
        return {"result": payload, "environment_fingerprint": confirmed,
                "environment_verified": confirmed is not None}

    def _certificate_result(self, job, lease_lost=None):
        try:
            if goldbach.digest(job["source"].encode("utf-8")) != job["source_sha256"]:
                raise ValueError("certificate source digest does not match the job")
            with ExitStack() as stack:
                if lease_lost is not None:
                    stack.enter_context(compile_lease(lease_lost, job.get("remaining_seconds")))
                stack.enter_context(self.verifier.workspace_reader())
                paths, _ = self._job_overlays({**job, "kind": "L1"}, stack, certificate=True)
                result = goldbach.certificate(self.verifier, job["source"], job["module"], job["statement"],
                                              job["allowed_imports"], overlays=paths)
            return {"result": result}
        except subprocess.TimeoutExpired:
            return {"error": "certificate export or readback exceeded its sandbox time budget"}
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            return {"error": (str(exc) or type(exc).__name__)[:1024]}

    def _loop(self, *, heartbeat=False):
        delay = 1
        idle_backoff = 0
        while not self.stop_event.is_set():
            try:
                if heartbeat:
                    self._heartbeat()
                    if self._pending_update:
                        self._drain_and_upgrade()
                    else:
                        self.stop_event.wait(self.heartbeat_interval)
                else:
                    started = time.monotonic()
                    if self.run_once(self.poll_wait):
                        idle_backoff = 0
                    else:
                        elapsed = time.monotonic() - started
                        with self._lock:
                            remaining = max(0, self._claim_cooldown_until - time.time())
                        if remaining:
                            sleep_for = min(remaining, max(1, self.poll_wait))
                            idle_backoff = 0
                        elif self.poll_wait and elapsed < min(1, self.poll_wait / 2):
                            # Back off when an older Host answers a long poll immediately.
                            idle_backoff = min(max(1, idle_backoff * 2), max(1, min(self.poll_wait, 15)))
                            sleep_for = idle_backoff
                        else:
                            idle_backoff = 0
                            sleep_for = max(0, 1 - elapsed)
                        if self.selfcheck_interval:
                            sleep_for = min(sleep_for, max(0, self._selfcheck_due - time.monotonic()) or 1)
                        self.stop_event.wait(sleep_for)
                delay = 1
            except (*TRANSPORT_ERRORS, subprocess.SubprocessError) as exc:
                detail = str(exc) if isinstance(exc, (AdmissionProbeError, CertificateSessionTooShort)) else type(exc).__name__
                pending_claim = self._verification_replay and getattr(self._claim_ids, "value", None)
                busy = (heartbeat or pending_claim) and _transient_verifier_error(exc)
                wait = random.uniform(0.5, 1.0) if busy else delay
                LOG.warning("%s failed (%s), retrying in %.2fs", "Heartbeat" if heartbeat else "Claim or completion",
                            detail, wait)
                self.stop_event.wait(wait)
                delay = min(delay * 2, MAX_RETRY_DELAY)
            except Exception as exc:
                if is_checkpoint_enabled():
                    emit_checkpoint(
                        service="pm-worker",
                        layer="worker",
                        flow="verifier_queue",
                        stage="worker.slot.complete",
                        outcome="error",
                        worker_id=self.worker_id,
                        error_code=type(exc).__name__,
                        anomaly_flags=["slot_thread_fatal_exception"],
                        detail={
                            "thread": threading.current_thread().name,
                            "heartbeat_loop": heartbeat,
                            "message": str(exc),
                        },
                    )
                raise

    def start(self):
        if self._threads:
            return self
        self.stop_event.clear()
        self._selfcheck_due = time.monotonic() + random.uniform(0, 2)
        self._selfcheck_instance = secrets.token_hex(16)
        self._selfcheck_generation = None
        self._selfcheck_retired = False
        self._shared_drafts_confirmed = False
        self._verification_replay = False
        self._selfcheck_result = None
        self._selfcheck_reported = None
        self._threads = [threading.Thread(target=self._loop, name=f"proofmesh-slot-{i}")
                         for i in range(self.max_concurrency)]
        self._threads.append(threading.Thread(target=self._loop, kwargs={"heartbeat": True}, name="proofmesh-heartbeat"))
        for thread in self._threads:
            thread.start()
        return self

    def stop(self):
        with self._lock:
            self.stop_event.set()
            self._lock.notify_all()
        for thread in self._threads:
            thread.join()
        self._threads.clear()

    def __enter__(self):
        return self.start()

    def __exit__(self, *exc):
        self.stop()


def request_host_json(url, token, path):
    parts = urlsplit(url)
    if parts.scheme not in ("http", "https") or not parts.netloc:
        raise ValueError("Host URL must be an absolute http(s) URL")
    headers = {"Authorization": "Bearer " + token} if token else {}
    request = Request(url.rstrip("/") + path, headers=headers)
    with build_opener(NoRedirect).open(request, timeout=30) as response:
        try:
            return json.load(response)
        except ValueError as exc:
            raise ValueError(f"Host returned invalid JSON for {path}") from exc


def load_host_admission(url, token, *, once=False):
    delay = 1
    retries = 0
    while True:
        try:
            return request_host_json(url, token, "/api/verifiers/admission")
        except IncompleteRead:
            # The initial admission policy is a GET, so a truncated body can be retried.
            detail = "IncompleteRead"
        except HTTPError as exc:
            exc.close()
            if exc.code != 503:
                raise
            detail = "HTTP 503"
        except (URLError, ConnectionError, TimeoutError) as exc:
            cause = exc.reason if isinstance(exc, URLError) else exc
            if (not isinstance(cause, OSError) or isinstance(cause, ssl.SSLError)
                    or isinstance(cause, socket.gaierror) and cause.errno != socket.EAI_AGAIN):
                raise
            detail = type(cause).__name__
        except BadStatusLine:
            # Transient transport noise (proxy/Host hiccup): retry the GET.
            # InvalidURL/LineTooLong signal configuration errors and stay permanent.
            detail = "BadStatusLine"
        if once and retries >= ONCE_ADMISSION_RETRIES:
            raise ValueError(f"Host admission still unavailable after {retries + 1} attempts ({detail})")
        LOG.warning("Host admission unavailable (%s), retrying in %ss", detail, delay)
        time.sleep(delay)
        retries += 1
        delay = min(delay * 2, MAX_RETRY_DELAY)


@contextmanager
def local_worker_id(path, member_id):
    path = path.expanduser().resolve()
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with path.with_name(path.name + ".lock").open("a+b") as lock:
        try:
            if os.name == "nt":
                import msvcrt
                lock.seek(0)
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as exc:
            raise ValueError(f"Cannot lock Worker instance file {path}. Use a separate --instance-file for each running instance.") from exc
        try:
            with path.open(encoding="ascii") as stream:
                instance = stream.read(64).strip()
        except FileNotFoundError:
            hostname = re.sub(r"[^A-Za-z0-9_.-]", "-", socket.gethostname())[:12] or "local"
            instance = hostname + "-" + secrets.token_hex(16)
            atomic_write(path, instance + "\n")
        if not re.fullmatch(r"[A-Za-z0-9_.-]{1,12}-[a-f0-9]{32}", instance):
            raise ValueError(f"Invalid Worker instance file: {path}")
        yield f"{member_id}-{instance}"


MAX_TOKEN_BYTES = 4096


def read_token_file(path):
    path = Path(path).expanduser()
    try:
        with path.open("rb") as stream:
            stat = os.fstat(stream.fileno())
            if os.name != "nt" and stat.st_mode & 0o077:
                raise ValueError(f"worker token file is group/world accessible; run chmod 600 {path}")
            if os.name != "nt" and stat.st_uid != os.getuid():
                raise ValueError(f"worker token file must be owned by the current user: {path}")
            if stat.st_size > MAX_TOKEN_BYTES:
                raise ValueError(f"worker token file is too large (max {MAX_TOKEN_BYTES} bytes)")
            value = stream.read(MAX_TOKEN_BYTES + 1).decode("utf-8").strip()
    except OSError as exc:
        raise ValueError(f"cannot read worker token file: {exc}") from exc
    if len(value.encode()) > MAX_TOKEN_BYTES:
        raise ValueError(f"worker token file is too large (max {MAX_TOKEN_BYTES} bytes)")
    if not value:
        raise ValueError("worker token file is empty")
    return value


def running_zipapp():
    """True when this Worker was imported from inside a ``.pyz`` archive.

    It must look at *this* module's loader: ``__main__`` is whatever process
    started us (pytest, for instance, which some environments load through a
    zipimporter), and that says nothing about how the Worker itself was loaded.
    """
    import zipimport
    return isinstance(globals().get("__loader__"), zipimport.zipimporter)


def replay_command():
    """Return the program prefix that replays this Worker's own command line.

    A ``worker.pyz`` deployment has no ``proofmesh`` console script, so a command
    starting with it cannot be replayed there.  The archive form therefore names
    the interpreter and the real path of the running archive, shell-quoted.
    """
    if running_zipapp() or Path(sys.argv[0]).suffix.lower() == ".pyz":
        return f"python {shlex.quote(sys.argv[0] or 'worker.pyz')}"
    return "python -m proofmesh.worker"


def _probe_url_text(url):
    """The Host URL as printed in the probe report: no userinfo, no query."""
    parts = urlsplit(url)
    netloc = parts.netloc.rsplit("@", 1)[-1]
    return urlunsplit((parts.scheme, netloc, parts.path.rstrip("/"), "", ""))


def _probe_http_error(exc):
    """Describe an HTTPError for the probe report, quoting the Host error body."""
    detail = {"http_status": exc.code}
    body = getattr(exc, "probe_body", None)
    if body is None:
        body = _read_error_body(exc)
    if body:
        detail["body"] = body
    return detail


def _probe_step(call, describe=None):
    """Run one Host call and return ``(ok, detail)``; HTTP and transport problems do not raise."""
    try:
        response = call()
        detail = {"ok": True}
        if describe is not None:
            detail.update(describe(response))
    except HTTPError as exc:
        detail = _probe_http_error(exc)
        detail["ok"] = False
        return False, detail
    except (URLError, OSError) as exc:
        reason = exc.reason if isinstance(exc, URLError) else exc
        return False, {"ok": False, "error": f"{type(reason).__name__}: {reason}"}
    except (ValueError, TypeError) as exc:
        return False, {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
    return True, detail


def probe_host(worker, out=None):
    """Prove that one heartbeat, one admission read and one claim reached the Host.

    ``--once`` cannot answer this question. ``run_once`` returns ``False`` both
    when the Host answered with no job and when the Worker never sent a claim at
    all (compile slot busy, memory pressure, unpromoted self-check), and the CLI
    discards that return value. This probe issues the three requests itself, so a
    step is green only when the Host really answered it with a 2xx.

    The claim is deliberately limited to this member's own nodes and does not
    wait, but the Host may still return a job: it is reported and never executed
    (the Host reclaims the lease when it expires). One JSON document goes to
    stdout; the return value is the process exit code.
    """
    out = sys.stdout if out is None else out
    admission_path = ("admission?worker_id=" + quote(worker.worker_id, safe="")
                      + "&tier=" + quote(worker.tier, safe=""))
    def describe_admission(policy):
        if not isinstance(policy, dict):
            raise ValueError("admission policy is not a JSON object")
        probes = policy.get("probes")
        return {"baseline_id": policy.get("baseline_id"),
                "session_seconds": policy.get("session_seconds"),
                "probe_groups": sorted(probes) if isinstance(probes, dict) else [],
                "challenge": "admission_challenge" in policy}

    def describe_claim(response):
        if not isinstance(response, dict) or "job" not in response:
            raise ValueError("claim response has no job field")
        if response.get("selfcheck_retired"):
            raise ValueError("claim rejected: selfcheck_retired")
        job = response["job"]
        detail = {"claimed_job": job is not None}
        if job is not None:
            detail["job_id"] = job.get("job_id") or job.get("task_id")
            detail["warning"] = ("the probe claimed a job and will not run it; "
                                 "the Host reclaims the lease when it expires")
        return detail

    steps = {}
    _, steps["heartbeat"] = _probe_step(lambda: worker._heartbeat(), lambda _response: {"answered": True})
    _, steps["admission"] = _probe_step(lambda: worker._request(admission_path), describe_admission)
    claim = dict(worker_id=worker.worker_id, backend=worker.verifier.backend,
                 kinds=list(worker.kinds), classes=list(worker.classes),
                 wait_seconds=0, only_own=True, claim_id=uuid.uuid4().hex)
    if worker._selfcheck_generation is not None:
        claim["instance_id"] = worker._selfcheck_instance
    if worker._selfcheck_retired:
        steps["heartbeat"] = {"ok": False, "error": "selfcheck_retired"}
        steps["claim"] = {"ok": False, "error": "retired instance cannot claim"}
    else:
        _, steps["claim"] = _probe_step(
            lambda: worker._post("jobs/claim", claim, timeout=PROBE_HOST_TIMEOUT), describe_claim)

    report = {
        "probe": "host_compatibility",
        "url": _probe_url_text(worker.url),
        "worker_id": worker.worker_id,
        "tier": worker.tier,
        "backend": worker.verifier.backend,
        "worker_version": WORKER_VERSION,
        "protocol_version": WORKER_PROTOCOL,
        "steps": steps,
        "ok": all(step["ok"] for step in steps.values()),
    }
    json.dump(report, out, indent=2, sort_keys=True)
    out.write("\n")
    out.flush()
    return 0 if report["ok"] else 1


def parse_worker_arguments(parser, argv):
    """Parse ``argv`` and let the preset fill in every option it did not state."""
    args = parser.parse_args(argv)
    apply_preset(parser, args, stated_options(parser, argv), WORKER_PRESETS, args.preset)
    return args


def worker_parser():
    parser = argparse.ArgumentParser(prog="proofmesh verifier-worker", description=__doc__)
    add_local_options(parser, images=False)
    add_l1_options(parser, images=False, external="sandbox-external")
    # Removed from the contract, still accepted for one release so an existing
    # deployment script keeps starting; the values are inert metadata.
    parser.add_argument("--l1-image", help=argparse.SUPPRESS)
    parser.add_argument("--l2-image", help=argparse.SUPPRESS)
    parser.add_argument("--url")
    parser.add_argument("--worker-id")
    parser.add_argument("--instance-file", type=Path,
                        help="persistent local identity for one admitted Worker instance")
    token_source = parser.add_mutually_exclusive_group()
    token_source.add_argument("--token")
    token_source.add_argument("--token-file", type=Path,
                              help="private file containing the verifier device token")
    parser.add_argument("--dev-mock", action="store_true",
                        help="run the mock verifier backend instead of Lean (development and CI only)")
    # BRK-6: ``--backend`` no longer selects anything.  It is accepted for one
    # release so an existing worker-bundle.json argv or systemd unit keeps
    # starting; the value is inert and ``--dev-mock`` is the only mock switch.
    parser.add_argument("--backend", help=argparse.SUPPRESS)
    parser.add_argument("--only-own", action=argparse.BooleanOptionalAction, default=None)
    parser.add_argument("--admission", action="store_true",
                        help="prove the in-place environment before claiming team drafts or certificates")
    parser.add_argument("--tier", choices=TIERS,
                        help=f"image tier this Worker runs in (default: ${TIER_ENV}, then basic)")
    parser.add_argument("--max-concurrency", type=int)
    parser.add_argument("--classes", help="comma-separated job classes this Worker accepts (SHORT, LONG)")
    parser.add_argument("--reserve-short-slot", action=argparse.BooleanOptionalAction, default=None,
                        help="cap LONG jobs at max_concurrency-1 so one slot stays free for short checks")
    parser.add_argument("--policy", dest="baseline_policy",
                        help="local admission policy (pinned toolchain, Lake manifest and compile probes)")
    parser.add_argument("--build", action=argparse.BooleanOptionalAction, default=None,
                        help="claim module build jobs for imports no online verifier can provide")
    parser.add_argument("--l1-timeout", type=int)
    parser.add_argument("--memory-tier", choices=MEMORY_TIERS,
                        help="memory capacity tier advertised to the Host (defaults to the L1 sandbox limit)")
    parser.add_argument("--l2-timeout", type=int)
    parser.add_argument("--poll-wait", type=float)
    parser.add_argument("--heartbeat-interval", type=float)
    parser.add_argument("--selfcheck-interval", type=float,
                        help=f"seconds between Lean self-checks (default {SELFCHECK_INTERVAL}, max {MAX_SELFCHECK_INTERVAL}; 0 disables)")
    parser.add_argument("--once", action="store_true")
    parser.add_argument("--probe-host", action="store_true",
                        help="send one heartbeat, one admission read and one claim to the Host, "
                             "print per-step JSON and exit non-zero unless all three answered")
    parser.add_argument("--auto-update", action="store_true")
    parser.add_argument("--update-source", help="trusted local directory or HTTPS git repository")
    parser.add_argument("--update-cooldown", type=float, default=300)
    parser.add_argument("--preset", choices=preset_names(WORKER_PRESETS),
                        help="fill deployment defaults the command line does not state")
    parser.add_argument("--print-command", action="store_true",
                        help="print the expanded command line before starting")
    parser.add_argument("--version", action="version", version=WORKER_VERSION)
    return parser


def main(argv=None):
    parser = worker_parser()
    argv = list(sys.argv[1:] if argv is None else argv)
    # A preset never overrides a stated flag; ``--print-command`` reports the
    # expanded command without starting anything differently.
    args = parse_worker_arguments(parser, argv)
    if args.probe_host and args.once:
        parser.error("--probe-host already sends one heartbeat and one claim; drop --once")
    if args.probe_host and args.admission:
        parser.error("--probe-host reads the admission policy itself; drop --admission")
    if args.print_command:
        # What --print-command writes is a log line, an issue report or a unit file,
        # so the URL-bearing options are validated *before* anything is rendered: an
        # invalid URL fails the run instead of being echoed.  The renderer also
        # strips userinfo, which covers a URL that slipped past this check.
        try:
            if args.url is not None:
                validate_host_url(args.url, secure_for="verifier admission" if args.admission else None)
            if args.update_source is not None:
                build_upgrade_spec(WORKER_VERSION, args.update_source)
        except (OSError, ValueError) as exc:
            parser.error(str(exc))
        print(render_command(parser, args, prog=replay_command()), file=sys.stderr)
    # Lean is the production backend; --dev-mock is the only way to ask for mock.
    # Normalize once, here, so no later config merge can silently re-enable mock.
    backend = "mock" if args.dev_mock else "lean"
    if args.backend is not None:
        deprecation_warning("worker:backend-flag",
                            "--backend no longer selects a verifier backend: the value is ignored. "
                            "Pass --dev-mock to run the mock backend (development and CI only)")
    if args.l1_image or args.l2_image:
        deprecation_warning("worker:image-flags",
                            "--l1-image/--l2-image were removed from the Worker contract and are inert metadata")
    if args.auto_update and (running_zipapp() or Path(sys.argv[0]).suffix.lower() == ".pyz"):
        parser.error("worker.pyz cannot self-update; replace the Worker from the Engine release and restart it")
    try:
        config = load_verifier_config(args.config, auto_discover=not args.no_auto_discover)
        if config.get("backend") == "mock":
            # BRK-6: a verifier.json written before the flag removal must not keep
            # a production Worker on the mock backend.  Warn and stay Lean.
            deprecation_warning("worker:config-backend",
                                'verifier config "backend": "mock" no longer enables the mock backend; '
                                "the Worker runs Lean unless --dev-mock is passed")
        paths = resolve_local_paths(args, config)
        keys = ("worker_id", "max_concurrency", "l1_timeout", "l2_timeout", "poll_wait",
                "heartbeat_interval", "only_own", "l1_sandbox", "l1_memory_limit", "sandbox_external",
                "tier", "classes", "reserve_short_slot", "build", "selfcheck_interval", "memory_tier")
        options = {key: config[key] for key in keys if key in config}
        for key in keys:
            value = getattr(args, key)
            if value is not None:
                options[key] = value
        if os.environ.get("PROOFMESH_PARTICIPANT") == "1":
            options["only_own"] = args.only_own is not False
        tier = options.get("tier") or os.getenv(TIER_ENV) or "basic"
        if tier not in TIERS:
            raise ValueError(f"invalid verifier tier {tier!r}: expected basic or heavy")
        options["tier"] = tier
        baseline_policy = args.baseline_policy or config.get("policy")
        url = args.url or config.get("url") or os.getenv("PROOFMESH_URL")
        if not url:
            raise ValueError("set --url, verifier config url, or PROOFMESH_URL")
        token = args.token if args.token is not None else config.get("token")
        if args.token_file is not None:
            token = read_token_file(args.token_file)
        elif token is None:
            token = os.getenv(config.get("token_env", "PROOFMESH_TOKEN"))
        with ExitStack() as instance:
            if args.admission:
                validate_host_url(url, secure_for="verifier admission")
                try:
                    policy = load_host_admission(url, token, once=args.once)
                except KeyboardInterrupt:
                    return 130
                if not options.get("worker_id"):
                    config_path = args.config or os.getenv("PROOFMESH_VERIFIER_CONFIG") or DEFAULT_CONFIG_PATHS[0]
                    config_path = Path(config_path)
                    identity_path = args.instance_file or config_path.with_suffix(".instance-id")
                    options["worker_id"] = instance.enter_context(local_worker_id(identity_path, policy["member_id"]))
                    print(f"ProofMesh Worker ID: {options['worker_id']}", file=sys.stderr)

            def restart():
                instance.close()
                worker._restart()

            worker = VerifierWorker(url, token=token, project_dir=paths["lean_project"],
                                    lean_bin=paths["lean_bin"], toolkit_dir=paths["toolkit_dir"],
                                    goldbach_repo=paths["goldbach_repo"], auto_update=args.auto_update,
                                    update_source=args.update_source, update_cooldown=args.update_cooldown,
                                    argv=argv, admission=args.admission, baseline_policy=baseline_policy,
                                    l1_image=args.l1_image, l2_image=args.l2_image,
                                    reexec=restart, backend=backend, **options)
            if args.probe_host:
                return probe_host(worker)
            if args.once:
                worker._heartbeat()
                worker._drain_and_upgrade()
                worker.run_once()
            else:
                try:
                    with worker:
                        worker.stop_event.wait()
                except KeyboardInterrupt:
                    pass
    except (OSError, ValueError) as exc:
        parser.error(str(exc))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
