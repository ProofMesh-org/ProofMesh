"""Check the verifier admission contract: policy schema, tier derivation and grants.

The single-container model removed the image whitelists and the three-tier
(shared/advanced) admission.  A Worker proves its environment in place, reports
its image tier and the Host derives the covered kinds from that evidence.
"""

import json
import os
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import asdict
from types import SimpleNamespace
from urllib.error import URLError

import pytest

from proofmesh import goldbach, worker as worker_module
from proofmesh.admission import AdmissionPolicy, digest, fingerprint
from proofmesh.db import ProofMeshDB
from proofmesh.server import ProofMeshHTTPServer
from proofmesh.service import ProofMeshService
from proofmesh.verifier import Verifier, VerifyResult
from proofmesh.verifier_pool import LeaseConflict, RemoteVerifier, matching_workers, verification_requester
from proofmesh.worker import CertificateSessionTooShort, VerifierWorker
from test_mcp_and_merger import http
from test_v02_ops import team_server
from test_v20a_multi_planner_dispatch import roster
from test_v20b_decoupled_verifier_pool import rejected


# Kept for the sibling suites that import these helper names.  The image values
# themselves are no longer part of the admission contract.
IMAGE = "example.invalid/proofmesh@sha256:" + "a" * 64
NEXT_IMAGE = "example.invalid/proofmesh@sha256:" + "b" * 64
BASELINE = dict(project_revision="c" * 40, lean_toolchain="leanprover/lean4:v4.36.0",
                lake_manifest_sha256="d" * 64)
POLICY_PROBES = {"mathlib": ["Mathlib"], "std": ["Std"]}
HEAVY_PROBES = {"L2": True, "CERTIFICATE": True}
MODULE = "Conjectures.Demo.TeamCertificate"
SIGNATURE = "theorem admittedDraft : True"
SOURCE = SIGNATURE + " := by trivial\n"
SUCCESS = asdict(VerifyResult(True, True, [], "", "", 0, None, "lean", True))
CAPABLE_INVENTORY = {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"], "module_builds": [],
                     "image_tier": "basic", "local_environment_id": "sha256:" + "a" * 64}


def _policy(path, *, baseline=BASELINE, image=IMAGE, revoked=()):
    """Write a current project policy.

    ``image``/``revoked`` stay in the signature for the sibling suites that still
    pass them; the image whitelist was deleted with the sibling-container model.
    """
    path.write_text(json.dumps(dict(baseline=baseline, probes=dict(POLICY_PROBES))), encoding="utf-8")


@pytest.fixture
def pool(tmp_path):
    policy = tmp_path / "admission.json"
    _policy(policy)
    with closing(ProofMeshDB(tmp_path / "board.sqlite3")) as db:
        yield RemoteVerifier(db, "lean", l1_timeout=5, affinity_grace_seconds=0, admission_policy=policy)


def _json(base, route, token=None, data=None):
    return json.loads(http(base, route, data, token)[1])


def _tier_name(tier):
    """Accept the legacy shared/advanced names one release longer."""
    return "heavy" if tier in ("heavy", "advanced") else "basic"


def _solve(challenge, baseline, *, ok=True, compiler_checked=True, toolchain=None, challenge_id=None,
           nonce=None, source_sha256=None):
    """Build the challenge evidence a Worker returns after compiling the Host probe."""
    probe = challenge["probe"]
    return dict(challenge_id=challenge_id or challenge["challenge_id"],
                nonce=nonce or challenge["nonce"],
                source_sha256=source_sha256 or probe["source_sha256"],
                ok=ok, compiler_checked=compiler_checked,
                reported_toolchain=baseline["lean_toolchain"] if toolchain is None else toolchain)


def _admit(pool, member_id, worker_id, *, solved=True, **evidence):
    """Grant admission the way a real Worker does: solve the Host challenge first."""
    if solved:
        approved = pool.policy()
        issued = pool.admission_probe(member_id, worker_id,
                                      baseline_id=evidence.get("baseline_id") or approved.baseline_id,
                                      tier=evidence.get("tier", "basic"))
        evidence["challenge"] = _solve(issued, approved.baseline)
    return pool.admit(member_id, worker_id, **evidence)


def _http_challenge(base, token, worker_id, *, tier="basic", route="/api/verifiers/"):
    """Ask the Host for a one-time challenge and answer it like a Worker would."""
    policy = _json(base, route + "admission?worker_id=" + worker_id + "&tier=" + _tier_name(tier), token)
    return _solve(policy["admission_challenge"], policy["baseline"])


def _register(base, token, worker_id, *, tier="basic", image=IMAGE, capabilities=None):
    route = "/api/verifiers/"
    tier = _tier_name(tier)
    caps = dict(CAPABLE_INVENTORY, image_tier=tier, **(capabilities or {}))
    _json(base, route + "heartbeat", token, dict(worker_id=worker_id, backend="lean", worker_version="2.11.0",
                                                  capabilities=caps))
    policy = _json(base, route + "admission?worker_id=" + worker_id + "&tier=" + tier, token)
    probes = dict.fromkeys(policy["probes"], True)
    if tier == "heavy":
        probes.update(HEAVY_PROBES)
    return _json(base, route + "admission", token, dict(
        worker_id=worker_id, tier=tier, baseline_id=policy["baseline_id"], probes=probes,
        challenge=_solve(policy["admission_challenge"], policy["baseline"])))["session"]


def _draft(pool, source=SOURCE, allowed_imports=()):
    with verification_requester("alice"):
        return pool.verify(source, SIGNATURE, allow_sorry=True, allowed_imports=allowed_imports)


def fake_probe_primitives(monkeypatch, events=None):
    """Replace the execution-layer in-place probe primitives with recorders."""
    state = {"compiles": 0}

    def primitives():
        def verify_toolchain_baseline(verifier, baseline):
            if events is not None:
                events.append(("baseline", baseline["lean_toolchain"]))

        def compile_probes(verifier, probes):
            state["compiles"] += 1
            if events is not None:
                events.append(("compile", tuple(sorted(probes))))
            return dict.fromkeys(probes, True)

        return verify_toolchain_baseline, compile_probes

    monkeypatch.setattr(worker_module, "probe_primitives", primitives)
    # The Host-issued challenge is compiled here in production; the tests answer it
    # without a Lean toolchain, exactly like the cached environment probes above.
    original_verify = Verifier.verify

    def verify(instance, source, signature, **kwargs):
        if str(kwargs.get("audit_target", "")).startswith("proofMeshAdmission_"):
            return VerifyResult(**SUCCESS)
        return original_verify(instance, source, signature, **kwargs)

    monkeypatch.setattr(Verifier, "verify", verify)
    monkeypatch.setattr(worker_module, "local_toolchain", lambda verifier: BASELINE["lean_toolchain"])
    return state


def fake_heavy_probes(monkeypatch, events=None):
    def preflight(self, source, signature, *, target_module=None, allowed_imports=None):
        if events is not None:
            events.append(("L2", tuple(sorted(allowed_imports or ()))))
        return VerifyResult(**SUCCESS)

    def certificate(verifier, source, module, statement, allowed_imports, *, overlays=()):
        if events is not None:
            events.append(("CERTIFICATE", module))
        return dict(source_sha256="0" * 64, kproof_sha256="0" * 64, kproof="", dependencies=[])

    monkeypatch.setattr(Verifier, "preflight", preflight)
    monkeypatch.setattr(goldbach, "certificate", certificate)


def admitted_worker(base, token, worker_id, *, tier="basic", **kwargs):
    return VerifierWorker(base, worker_id=worker_id, token=token, backend="lean",
                          l1_sandbox="none", sandbox_external=True, admission=True, tier=tier,
                          selfcheck_interval=0, **kwargs)


# --- policy schema (DEL-16/BRK-14) -------------------------------------------------------------

def test_policy_requires_a_project_baseline_and_probes(tmp_path):
    path = tmp_path / "policy.json"
    path.write_text(json.dumps(dict(baseline=BASELINE, probes=dict(POLICY_PROBES))))
    policy = AdmissionPolicy(path)
    assert policy.baseline == BASELINE
    assert policy.probes == POLICY_PROBES
    assert policy.describe("bob") == dict(baseline=BASELINE, baseline_id=policy.baseline_id,
                                          probes=POLICY_PROBES, session_seconds=3600)

    # The Goldbach baseline shape and the policy flavor switch are gone (DEL-18).
    for configuration in (
        dict(baseline=BASELINE),
        dict(baseline=dict(goldbach_commit="c" * 40, lean_toolchain=BASELINE["lean_toolchain"],
                           lake_manifest_sha256=BASELINE["lake_manifest_sha256"]), probes=dict(POLICY_PROBES)),
        dict(baseline=BASELINE, probes={}),
        dict(baseline=BASELINE, probes=dict(POLICY_PROBES), session_seconds=10),
    ):
        path.write_text(json.dumps(configuration))
        with pytest.raises(ValueError):
            AdmissionPolicy(path)


@pytest.mark.parametrize("field", ["images", "image_profiles", "image_profiles_version", "profiles",
                                   "worker_bindings", "revoked_images", "advanced_workers"])
def test_policy_accepts_and_ignores_the_deprecated_whitelist_fields(tmp_path, field, capsys):
    """One release of grace: an existing policy keeps loading, with a warning.

    The whitelist mechanisms are gone -- the Worker tier and the probes decide
    coverage -- but a deployment must not break on upgrade just because its
    policy file still names them.
    """
    path = tmp_path / "policy.json"
    path.write_text(json.dumps(dict(baseline=BASELINE, probes=dict(POLICY_PROBES), **{field: {}})))
    deprecated = AdmissionPolicy(path)
    assert field in capsys.readouterr().err
    plain = tmp_path / "plain.json"
    _policy(plain)
    approved = AdmissionPolicy(plain)
    # Ignored, not interpreted: the authorization result is unchanged.
    assert deprecated.baseline_id == approved.baseline_id
    assert deprecated.images == frozenset() and deprecated.worker_bindings == {}


@pytest.mark.parametrize("probes", [{}, {"kproof": ["PrivateMath"]}, {"L2": ["Mathlib"]},
                                   {"project": []},
                                   {"project": ["PrivateMath\nset_option autoImplicit true"]}])
def test_policy_rejects_invalid_probes(tmp_path, probes):
    path = tmp_path / "policy.json"
    path.write_text(json.dumps(dict(baseline=BASELINE, probes=probes)))
    with pytest.raises(ValueError, match="probe"):
        AdmissionPolicy(path)


def test_baseline_id_covers_the_baseline_and_the_probe_set(tmp_path):
    path = tmp_path / "policy.json"
    _policy(path)
    original = AdmissionPolicy(path).baseline_id
    _policy(path, baseline={**BASELINE, "project_revision": "e" * 40})
    assert AdmissionPolicy(path).baseline_id != original
    _policy(path)
    path.write_text(json.dumps(dict(baseline=BASELINE, probes={"renamed": ["PrivateMath"]})))
    assert AdmissionPolicy(path).baseline_id != original
    assert AdmissionPolicy(path).baseline_id == fingerprint(
        dict(baseline=BASELINE, probes={"renamed": ["PrivateMath"]}))


# --- admission issuance (REF-9) -----------------------------------------------------------------

def test_issue_requires_a_registered_lean_worker_with_the_approved_baseline(pool):
    baseline_id = pool.policy().baseline_id
    probes = dict.fromkeys(POLICY_PROBES, True)
    with pytest.raises(PermissionError, match="register"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes)
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    with pytest.raises(PermissionError, match="baseline"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id="other", probes=probes)
    grant = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes)
    assert grant["tier"] == "basic"
    assert grant["expires_at"] - grant["server_time"] == 3600


def test_basic_worker_needs_policy_probes_and_heavy_adds_l2_and_certificate(pool):
    baseline_id = pool.policy().baseline_id
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    basic = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                       probes=dict.fromkeys(POLICY_PROBES, True))
    assert basic["tier"] == "basic"
    # Extra probe evidence is harmless; the required set is what matters.
    _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
               probes=dict(dict.fromkeys(POLICY_PROBES, True), extra=True))
    with pytest.raises(ValueError, match="probes"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                   probes={"mathlib": True, "std": False})
    with pytest.raises(ValueError, match="probes"):
        _admit(pool, "bob", "bob-box", tier="heavy", baseline_id=baseline_id,
                   probes=dict.fromkeys(POLICY_PROBES, True))
    heavy = _admit(pool, "bob", "bob-box", tier="heavy", baseline_id=baseline_id,
                       probes=dict(dict.fromkeys(POLICY_PROBES, True), **HEAVY_PROBES))
    assert heavy["tier"] == "heavy"


def test_legacy_tier_names_map_to_basic_and_heavy(pool):
    baseline_id = pool.policy().baseline_id
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    assert _admit(pool, "bob", "bob-box", tier="shared", baseline_id=baseline_id,
                      probes=dict.fromkeys(POLICY_PROBES, True))["tier"] == "basic"
    assert _admit(pool, "bob", "bob-box", tier="advanced", baseline_id=baseline_id,
                      probes=dict(dict.fromkeys(POLICY_PROBES, True), **HEAVY_PROBES))["tier"] == "heavy"
    with pytest.raises(PermissionError, match="tier"):
        _admit(pool, "bob", "bob-box", tier="gpu", baseline_id=baseline_id,
                   probes=dict.fromkeys(POLICY_PROBES, True))


def test_grant_binds_member_worker_and_baseline(pool):
    baseline_id = pool.policy().baseline_id
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    session = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                         probes=dict.fromkeys(POLICY_PROBES, True))["session"]
    with pool.db.transaction(write=False) as conn:
        assert pool.policy().has_current_grant(conn, "bob", "bob-box", time.time())
        assert not pool.policy().has_current_grant(conn, "bob", "other-box", time.time())
        pool.policy().authorize(conn, session, "bob", "bob-box", time.time(), claiming=True)
        with pytest.raises(PermissionError):
            pool.policy().authorize(conn, session, "alice", "bob-box", time.time(), claiming=True)
        with pytest.raises(PermissionError):
            pool.policy().authorize(conn, session + "x", "bob", "bob-box", time.time(), claiming=True)
    # Replacing the baseline invalidates the previous grant for claiming.
    _policy(pool.admission_policy, baseline={**BASELINE, "project_revision": "e" * 40})
    with pool.db.transaction(write=False) as conn:
        with pytest.raises(PermissionError):
            pool.policy().authorize(conn, session, "bob", "bob-box", time.time(), claiming=True)


# --- tier-derived coverage (REF-9) --------------------------------------------------------------

def test_basic_workers_never_cover_l2_or_certificates(pool):
    policy = pool.policy()
    basic = {"image_tier": "basic", "modules": ["Extension"], "module_builds": []}
    assert policy.authorized_environment("bob-box", "bob", basic, kind="L1")["profile"] == "basic"
    assert policy.authorized_environment("bob-box", "bob", basic, kind="AXIOMS") is not None
    assert policy.authorized_environment("bob-box", "bob", basic, kind="L2") is None
    assert policy.authorized_environment("bob-box", "bob", basic, kind="CERTIFICATE") is None
    heavy = {"image_tier": "heavy", "modules": ["Extension"], "l2_modules": ["Extension"]}
    assert policy.authorized_environment("bob-box", "bob", heavy, kind="L2")["profile"] == "heavy"
    assert policy.authorized_environment("bob-box", "bob", heavy, kind="CERTIFICATE") is not None
    assert policy.authorized_environment("bob-box", "bob", {"modules": []}, kind="L1") is None


def test_basic_heartbeat_cannot_join_the_l2_worker_set(tmp_path):
    with closing(ProofMeshDB(tmp_path / "board.sqlite3")) as db:
        policy_path = tmp_path / "policy.json"
        _policy(policy_path)
        pool = RemoteVerifier(db, "lean", admission_policy=policy_path)
        for worker, kind, tier, modules in (("basic-box", ["L1", "AXIOMS"], "basic", {}),
                                            ("heavy-box", ["L1", "AXIOMS", "L2"], "heavy",
                                             {"l2_modules": ["Std"]})):
            pool.record_heartbeat(worker, member_id="bob", trusted=True, backend="lean",
                                  worker_version="2.11.0",
                                  capabilities={"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"],
                                                "image_tier": tier, "kinds": kind, **modules})
        with db.transaction(write=False) as conn:
            workers = [row["worker_id"] for row in matching_workers(
                conn, backend="lean", kind="L2", required=None, requester="alice", now=time.time(),
                stale_seconds=90, policy=pool.policy())]
        assert workers == ["heavy-box"]


# --- worker admission probes (FEAT-7) -----------------------------------------------------------

def test_worker_probes_in_place_and_never_starts_a_container(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    events = []
    fake_probe_primitives(monkeypatch, events)
    fake_heavy_probes(monkeypatch, events)

    def fail(*args, **kwargs):
        raise AssertionError("the admission probe must not start a container")
    monkeypatch.setattr(worker_module.subprocess, "run", fail)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"],
                                          "module_builds": []})
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box", tier="heavy")
        grant, tier = worker._claim_session()
        assert grant["session"] and tier == "heavy"
    assert events[:3] == [("baseline", BASELINE["lean_toolchain"]),
                          ("compile", ("mathlib", "std")),
                          ("L2", ("Mathlib",))]
    assert events[3] == ("CERTIFICATE", worker_module.CERTIFICATE_PROBE_MODULE)
    cached, = worker._probe_cache.values()
    assert set(cached) == set(POLICY_PROBES) | set(HEAVY_PROBES)


def test_basic_worker_probes_once_per_baseline_and_tier(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_heavy_probes(monkeypatch)
    state = fake_probe_primitives(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"]})
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box")
        first = worker._claim_session()
        assert first[1] == "basic"
        worker._renew_grant_at = 0
        second = worker._claim_session()
        assert second[1] == "basic"
        assert state["compiles"] == 1  # DEBT-10: renewing only extends the session.
        _policy(pool.admission_policy, baseline={**BASELINE, "project_revision": "e" * 40})
        worker._renew_grant_at = 0
        assert worker._claim_session()[1] == "basic"
        assert state["compiles"] == 2  # A changed baseline forces a fresh probe.


def test_heavy_worker_requires_the_certificate_probe(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    monkeypatch.setattr(Verifier, "preflight", lambda *a, **kw: VerifyResult(**SUCCESS))

    def broken(*args, **kwargs):
        raise ValueError("invalid KProof")
    monkeypatch.setattr(goldbach, "certificate", broken)
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box", tier="heavy")
        with pytest.raises(ValueError, match="invalid KProof"):
            worker._claim_session()
    with pool.db.transaction(write=False) as conn:
        assert conn.execute("SELECT count(*) FROM verifier_admissions").fetchone()[0] == 0


def test_basic_worker_never_claims_a_certificate(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"]})
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box")
        posts = []
        original = worker._post

        def post(path, payload, timeout=10):
            posts.append(path)
            return original(path, payload, timeout)

        monkeypatch.setattr(worker, "_post", post)
        assert not worker.run_once(wait_seconds=0)
        assert "certificates/claim" not in posts
        assert posts[-1] == "jobs/claim"
        assert "L2" not in worker.kinds and "CERTIFICATE" not in worker.kinds


def test_heavy_worker_claims_certificates_after_the_probes(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    fake_heavy_probes(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"]})
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box", tier="heavy")
        assert worker.kinds == ["L1", "AXIOMS", "L2"]
        posts = []
        original = worker._post

        def post(path, payload, timeout=10):
            posts.append(path)
            if path == "certificates/claim":
                return {"job": None}
            return original(path, payload, timeout)

        monkeypatch.setattr(worker, "_post", post)
        assert not worker.run_once(wait_seconds=0)
        assert posts[0] == "heartbeat"
        assert posts.index("certificates/claim") < posts.index("jobs/claim")


def test_certificate_session_too_short_only_affects_the_heavy_tier(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    fake_heavy_probes(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"]})
    pool.admission_policy.write_text(json.dumps(dict(baseline=BASELINE, probes=POLICY_PROBES,
                                                     session_seconds=120)))
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        heavy = admitted_worker(base, keys["bob"], "bob-box", tier="heavy")
        with pytest.raises(CertificateSessionTooShort, match="session_seconds"):
            heavy._claim_session()
        basic = admitted_worker(base, keys["bob"], "bob-box")  # a basic Worker has no export budget
        assert basic._claim_session()[1] == "basic"


# --- grants at the HTTP layer -------------------------------------------------------------------

def test_shared_draft_admission_is_bound_to_member_instance_and_baseline(pool):
    keys, tokens = roster(alice="prover", bob="draft_verifier", another="draft_verifier")
    with team_server(ProofMeshService(pool.db, pool), tokens) as base, ThreadPoolExecutor(2) as clients:
        route = "/api/verifiers/"
        bob = keys["bob"]
        extension = "ResearchSupport.Fixture"
        source = f"import {extension}\n{SOURCE}"
        claim = dict(worker_id="bob-box", backend="lean", wait_seconds=0)
        _json(base, route + "heartbeat", bob, dict(worker_id=claim["worker_id"], backend="lean",
                                                  worker_version="2.11.0",
                                                  capabilities={**CAPABLE_INVENTORY, "modules": [extension]}))
        policy = _json(base, route + "admission", bob)
        probes = dict.fromkeys(policy["probes"], True)
        evidence = dict(worker_id=claim["worker_id"], tier="basic", baseline_id=policy["baseline_id"], probes=probes)
        rejected(403, http, base, route + "admission",
                 dict(evidence, baseline_id="other", challenge=_http_challenge(base, bob, "bob-box")), bob)
        rejected(400, http, base, route + "admission",
                 dict(evidence, probes={"mathlib": False}, challenge=_http_challenge(base, bob, "bob-box")), bob)
        denied = _draft(pool, source, [extension])
        assert not denied.ok and denied.errors == [f"No online verifier supports required imports: {extension}"]
        session = _json(base, route + "admission", bob,
                        dict(evidence, challenge=_http_challenge(base, bob, "bob-box")))["session"]

        draft = clients.submit(_draft, pool, source, [extension])
        strict = clients.submit(pool.verify, SOURCE, SIGNATURE)
        assert _json(base, route + "jobs/claim", bob, claim)["job"] is None
        rejected(403, http, base, route + "jobs/claim", dict(claim, session=""), bob)
        rejected(403, http, base, route + "jobs/claim", dict(claim, session=session), keys["another"])
        rejected(403, http, base, route + "jobs/claim", dict(claim, worker_id="other-box", session=session), bob)

        job = _json(base, route + "jobs/claim", bob, dict(claim, session=session, wait_seconds=1))["job"]
        assert job["source"] == source and job["preferred_member_id"] == "alice" and job["trust_tier"] == "DRAFT"
        assert job["required_imports"] == [extension]
        active = dict(worker_id=claim["worker_id"], lease_epoch=job["lease_epoch"], session=session)
        path = route + "jobs/" + job["job_id"]
        assert _json(base, path + "/heartbeat", bob, active)["ok"]
        assert _json(base, path + "/complete", bob, dict(active, result=SUCCESS))["ok"]
        assert draft.result(timeout=2).ok
        assert _json(base, route + "jobs/claim", bob, dict(claim, session=session))["job"] is None
        pool.close()
        assert not strict.result(timeout=2).ok


def test_grant_does_not_make_a_mock_worker_eligible_for_peer_drafts(pool):
    extension = "ResearchSupport.Fixture"
    capabilities = {**CAPABLE_INVENTORY, "modules": [extension]}
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean",
                          worker_version="2.11.0", capabilities=capabilities)
    policy = pool.policy()
    grant = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=policy.baseline_id,
                       probes=dict.fromkeys(policy.probes, True))

    def eligible(backend):
        with pool.db.transaction(write=False) as conn:
            workers = matching_workers(conn, backend=backend, kind="L1", required=json.dumps([extension]),
                                       requester="alice", now=time.time(), stale_seconds=90, policy=policy)
            return [worker["worker_id"] for worker in workers]

    assert eligible("lean") == ["bob-box"]
    pool.record_heartbeat("bob-box", backend="mock", member_id="bob", trusted=False,
                          capabilities=capabilities, worker_version="2.11.0")
    with pool.db.transaction(write=False) as conn:
        assert policy.has_current_grant(conn, "bob", "bob-box", time.time())
    assert eligible("mock") == []
    with pytest.raises(ValueError, match="admitted workers use the Lean backend"):
        pool.claim_job("bob-box", member_id="bob", trusted=False, backend="mock", session=grant["session"])


def test_baseline_upgrade_keeps_old_leases_and_requires_fresh_probes(pool):
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean",
                          worker_version="2.11.0", capabilities=CAPABLE_INVENTORY)
    baseline_id = pool.policy().baseline_id
    old = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                     probes=dict.fromkeys(POLICY_PROBES, True))["session"]
    with ThreadPoolExecutor(1) as clients:
        pending = clients.submit(_draft, pool)
        job = pool.claim_job("bob-box", member_id="bob", trusted=False, backend="lean", wait_seconds=1,
                             session=old)["job"]
        _policy(pool.admission_policy, baseline={**BASELINE, "project_revision": "e" * 40})
        with pytest.raises(PermissionError):
            pool.claim_job("bob-box", member_id="bob", trusted=False, backend="lean", session=old)
        lease = (job["job_id"], "bob-box", job["lease_epoch"])
        ownership = dict(member_id="bob", trusted=False, session=old)
        assert pool.heartbeat_job(*lease, **ownership)["ok"]
        assert pool.complete_job(*lease, SUCCESS, **ownership)["ok"]
        assert pending.result(timeout=2).ok
        fresh = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=pool.policy().baseline_id,
                           probes=dict.fromkeys(POLICY_PROBES, True))["session"]
        pending = clients.submit(_draft, pool)
        new_job = pool.claim_job("bob-box", member_id="bob", trusted=False, backend="lean", wait_seconds=1,
                                 session=fresh)["job"]
        assert new_job["baseline_id"] != job["baseline_id"]
        assert pool.complete_job(new_job["job_id"], "bob-box", new_job["lease_epoch"], SUCCESS,
                                 member_id="bob", trusted=False, session=fresh)["ok"]
        assert pending.result(timeout=2).ok


def test_admitted_draft_failover_keeps_source_and_rejects_previous_lease(pool):
    sessions = {}
    for worker in ("first", "second"):
        pool.record_heartbeat(worker, member_id=worker, trusted=False, backend="lean", worker_version="2.11.0",
                              capabilities=CAPABLE_INVENTORY)
        sessions[worker] = _admit(pool, worker, worker, tier="basic", baseline_id=pool.policy().baseline_id,
                                      probes=dict.fromkeys(POLICY_PROBES, True))["session"]
    with ThreadPoolExecutor(1) as clients:
        result = clients.submit(_draft, pool)
        first = pool.claim_job("first", member_id="first", trusted=False, backend="lean", wait_seconds=1,
                               session=sessions["first"])["job"]
        with pool.db.transaction() as conn:
            conn.execute("UPDATE verification_jobs SET lease_expires_at=0 WHERE job_id=?", (first["job_id"],))
        second = pool.claim_job("second", member_id="second", trusted=False, backend="lean",
                                session=sessions["second"])["job"]
        assert (second["job_id"], second["source"], second["baseline_id"]) == (
            first["job_id"], first["source"], first["baseline_id"])
        assert second["lease_epoch"] == first["lease_epoch"] + 1
        with pytest.raises((LeaseConflict, PermissionError)):
            pool.complete_job(first["job_id"], "first", first["lease_epoch"], SUCCESS, member_id="first",
                              trusted=False, session=sessions["first"])
        pool.complete_job(second["job_id"], "second", second["lease_epoch"], SUCCESS, member_id="second",
                          trusted=False, session=sessions["second"])
        assert result.result(timeout=2).ok


# --- circuit cooldown re-admission -------------------------------------------------------------

def test_circuit_cooldown_requires_fresh_probe_evidence(pool):
    baseline_id = pool.policy().baseline_id
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    now = time.time()
    with pool.db.transaction() as conn:
        conn.execute("""INSERT INTO verifier_member_circuits(member_id,confirmed_divergences,tripped_at,
            cooldown_until,probe_pending,reason) VALUES('bob',3,?,?,1,'confirmed divergence')""",
                     (now, now + 60))
    probes = dict.fromkeys(POLICY_PROBES, True)
    with pytest.raises(PermissionError, match="cooldown"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes)
    with pool.db.transaction() as conn:
        conn.execute("UPDATE verifier_member_circuits SET cooldown_until=? WHERE member_id='bob'", (now - 1,))
    with pytest.raises(ValueError, match="probes"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                   probes={"mathlib": True, "std": False})
    grant = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes)
    assert grant["session"]
    with pool.db.transaction(write=False) as conn:
        row = conn.execute("SELECT probe_pending,cooldown_until FROM verifier_member_circuits "
                           "WHERE member_id='bob'").fetchone()
    assert tuple(row) == (0, None)


def test_circuit_challenge_binds_the_probe_to_the_member(pool):
    baseline_id = pool.policy().baseline_id
    now = time.time()
    with pool.db.transaction() as conn:
        conn.execute("""INSERT INTO verifier_member_circuits(member_id,confirmed_divergences,tripped_at,
            cooldown_until,probe_pending,reason) VALUES('bob',3,?,?,1,'confirmed divergence')""",
                     (now, now - 1))
    with pool.db.transaction() as conn:
        challenge = pool.policy().challenge(conn, member_id="bob", worker_id="bob-box",
                                            baseline_id=baseline_id, now=now)
        assert challenge and challenge["probe"]["declaration"].startswith("proofMeshAdmission_")
    pool.record_heartbeat("bob-box", member_id="bob", trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    probe = challenge["probe"]
    evidence = dict(nonce=challenge["challenge_id"], source_sha256=probe["source_sha256"], ok=True,
                    compiler_checked=True, execution_class=None)
    # DEL-17: diagnostic_sha256 is no longer part of the evidence contract.
    with pytest.raises(ValueError, match="probes"):
        _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id,
                   probes={**evidence, "diagnostic_sha256": "0" * 64}, challenge_id=challenge["challenge_id"])
    grant = _admit(pool, "bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=evidence,
                       challenge_id=challenge["challenge_id"])
    assert grant["session"]


# --- worker identity and heartbeat --------------------------------------------------------------

def test_heartbeat_derives_capabilities_from_the_tier(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"],
                                          "module_builds": [], "mathlib_rev": "r" * 40})
    sent = []

    def post(path, payload, timeout=10):
        sent.append((path, payload))
        if path == "heartbeat":
            return {}
        raise AssertionError(path)

    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box", tier="heavy",
                                 baseline_policy=pool.admission_policy)
        monkeypatch.setattr(worker, "_post", post)
        worker._send_heartbeat()
        capabilities = sent[0][1]["capabilities"]
        assert capabilities["image_tier"] == "heavy"
        assert capabilities["kinds"] == ["L1", "AXIOMS", "L2"]
        assert capabilities["l2_modules"] == capabilities["modules"] == ["Std"]
        assert capabilities["modules_baseline_id"] == pool.policy().baseline_id
        assert capabilities["protocol_version"]
        # DEL-17: the two always-true constants are gone.
        assert "trusted_module_profiles" not in capabilities
        assert "root_package_check" not in capabilities
        basic = admitted_worker(base, keys["bob"], "basic-box")
        monkeypatch.setattr(basic, "_post", post)
        sent.clear()
        basic._send_heartbeat()
        basic_capabilities = sent[0][1]["capabilities"]
        assert basic_capabilities["image_tier"] == "basic"
        assert "l2_modules" not in basic_capabilities
        assert basic_capabilities["kinds"] == ["L1", "AXIOMS"]


def test_worker_instance_identity_survives_a_changed_hostname(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    fake_heavy_probes(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"toolchain": BASELINE["lean_toolchain"], "modules": ["Std"]})
    monkeypatch.setattr(worker_module.socket, "gethostname", lambda: "same-container-hostname")
    files = [pool.admission_policy.parent / name / "verifier.instance-id" for name in ("first", "second")]
    monkeypatch.setattr(worker_module, "DEFAULT_CONFIG_PATHS", [files[0].with_suffix(".json")])
    monkeypatch.delenv("PROOFMESH_VERIFIER_CONFIG", raising=False)
    monkeypatch.setenv("PROOFMESH_TOKEN", keys["bob"])
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        options = ["--url", base, "--admission", "--no-auto-discover", "--l1-sandbox", "none",
                   "--sandbox-external", "--poll-wait", "0", "--once"]
        assert worker_module.main(options) == 0
        assert worker_module.main([*options, "--instance-file", str(files[1])]) == 0
        first, second = ("bob-" + path.read_text().strip() for path in files)
        assert first != second and first.startswith("bob-same-contain-") and second.startswith("bob-same-contain-")
        with worker_module.local_worker_id(files[0], "bob") as reserved:
            assert reserved == first
            with pytest.raises(ValueError, match="separate --instance-file"):
                with worker_module.local_worker_id(files[0], "bob"):
                    pytest.fail("Two running instances must not share a profile")
        monkeypatch.setattr(worker_module.socket, "gethostname", lambda: "new-container-name")
        assert worker_module.main(options) == 0
        ignored = pool.admission_policy.parent / "explicit-worker.instance-id"
        assert worker_module.main([*options, "--instance-file", str(ignored), "--worker-id", "explicit"]) == 0
        assert not ignored.exists()


# --- CLI contract ------------------------------------------------------------------------------

class StubWorker:
    stop_event = None

    def __init__(self, url, **kwargs):
        type(self).captured = kwargs
        self._closed = False

    def _heartbeat(self):
        pass

    def _drain_and_upgrade(self):
        pass

    def run_once(self, *args, **kwargs):
        return False

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False


@pytest.fixture
def stub_worker(monkeypatch):
    import threading
    stub = type("StubWorkerStop", (StubWorker,), {"stop_event": threading.Event()})
    stub.captured = {}
    stub.stop_event.set()
    monkeypatch.setattr(worker_module, "VerifierWorker", stub)
    return stub


def test_worker_cli_passes_the_new_contract_flags(monkeypatch, stub_worker, tmp_path):
    monkeypatch.setattr(worker_module, "load_host_admission", lambda url, token, *, once=False: {"member_id": "bob"})
    monkeypatch.delenv("PROOFMESH_IMAGE_TIER", raising=False)
    policy = tmp_path / "policy.json"
    _policy(policy)
    base = ["--url", "http://127.0.0.1:1", "--admission", "--no-auto-discover", "--once",
            "--l1-sandbox", "none", "--sandbox-external", "--token", "pm_fixture",
            "--policy", str(policy), "--tier", "heavy"]
    assert worker_module.main(base) == 0
    captured = stub_worker.captured
    assert captured["admission"] is True and captured["tier"] == "heavy"
    assert captured["baseline_policy"] == str(policy)
    assert captured["sandbox_external"] is True
    # The image flags are accepted metadata only (DEP-1); nothing else is injected.
    assert captured["l1_image"] is None and captured["l2_image"] is None
    assert "unsafe_host_l1" not in captured
    without_tier = [item for item in base if item not in ("--tier", "heavy")]
    # The tier falls back to PROOFMESH_IMAGE_TIER, then basic.
    monkeypatch.setenv("PROOFMESH_IMAGE_TIER", "heavy")
    assert worker_module.main(without_tier) == 0
    assert stub_worker.captured["tier"] == "heavy"
    monkeypatch.delenv("PROOFMESH_IMAGE_TIER")
    assert worker_module.main(without_tier) == 0
    assert stub_worker.captured["tier"] == "basic"
    monkeypatch.setenv("PROOFMESH_IMAGE_TIER", "gpu")
    with pytest.raises(SystemExit) as exc:
        worker_module.main(without_tier)
    assert exc.value.code == 2


@pytest.mark.parametrize("removed", [["--remote-l2"], ["--unsafe-host-l1"],
                                     ["--baseline-policy", "policy.json"], ["--admission", "auto"]])
def test_worker_cli_rejects_the_removed_flags(removed):
    with pytest.raises(SystemExit) as exc:
        worker_module.main(["--url", "http://127.0.0.1:1", *removed])
    assert exc.value.code == 2


def test_worker_cli_accepts_the_deprecated_image_flags(monkeypatch, stub_worker, tmp_path, capsys):
    """DEP-1: an existing launcher keeps working for one release and is told so."""
    monkeypatch.setattr(worker_module, "load_host_admission", lambda url, token, *, once=False: {"member_id": "bob"})
    policy = tmp_path / "policy.json"
    _policy(policy)

    def fail(*args, **kwargs):
        raise AssertionError("the image flags must not start a container")
    monkeypatch.setattr(worker_module.subprocess, "run", fail)
    assert worker_module.main(["--url", "http://127.0.0.1:1", "--admission", "--no-auto-discover", "--once",
                               "--l1-sandbox", "none", "--sandbox-external", "--token", "pm_fixture",
                               "--policy", str(policy), "--l1-image", "pinned:l1", "--l2-image", "pinned:l2"]) == 0
    error = capsys.readouterr().err
    assert "deprecation warning" in error and "--l1-image" in error and "--l2-image" in error
    captured = stub_worker.captured
    assert captured["l1_image"] == "pinned:l1" and captured["l2_image"] == "pinned:l2"
    assert captured["sandbox_external"] is True


def test_worker_help_hides_the_removed_flags():
    result = subprocess.run([sys.executable, "-m", "proofmesh.cli", "verifier-worker", "--help"],
                            capture_output=True, text=True, timeout=60)
    assert result.returncode == 0, result.stderr
    for removed in ("--l1-image", "--l2-image", "--remote-l2", "--unsafe-host-l1", "--baseline-policy"):
        assert removed not in result.stdout
    for added in ("--admission", "--tier", "--policy", "--sandbox-external"):
        assert added in result.stdout


def test_once_admission_waits_for_the_host_policy(pool, monkeypatch, capsys):
    keys, tokens = roster(bob="draft_verifier")
    pool.admission_policy.write_text("invalid policy", encoding="utf-8")
    delays = []
    monkeypatch.setattr(worker_module.time, "sleep", delays.append)
    monkeypatch.setenv("PROOFMESH_TOKEN", keys["bob"])
    monkeypatch.delenv("PROOFMESH_VERIFIER_CONFIG", raising=False)
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        with pytest.raises(SystemExit) as exc:
            worker_module.main(["--url", base, "--admission", "--no-auto-discover", "--once"])
    assert exc.value.code == 2
    assert delays == [1, 2, 4, 8, 15, 15]
    assert "Host admission still unavailable after 7 attempts (HTTP 503)" in capsys.readouterr().err


def test_once_admission_starts_after_connection_refusal(pool, monkeypatch, stub_worker):
    keys, tokens = roster(bob="draft_verifier")
    request_json = worker_module.request_host_json
    delays = []
    failures = iter((ConnectionRefusedError(), TimeoutError()))

    def request(url, token, path):
        if (error := next(failures, None)) is not None:
            raise URLError(error)
        return request_json(url, token, path)

    monkeypatch.setattr(worker_module, "request_host_json", request)
    monkeypatch.setattr(worker_module.time, "sleep", delays.append)
    monkeypatch.setenv("PROOFMESH_TOKEN", keys["bob"])
    monkeypatch.delenv("PROOFMESH_VERIFIER_CONFIG", raising=False)
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        assert worker_module.main(["--url", base, "--admission", "--no-auto-discover", "--once",
                                   "--l1-sandbox", "none", "--sandbox-external"]) == 0
    assert delays == [1, 2]
    assert stub_worker.captured["admission"] is True


# --- custom probes -----------------------------------------------------------------------------

def test_custom_policy_probes_the_project_import_in_place(pool, monkeypatch):
    project = {**BASELINE}
    config = dict(baseline=project, probes={"project": ["PrivateMath"]})
    pool.admission_policy.write_text(json.dumps(config))
    keys, tokens = roster(alice="prover", bob="draft_verifier")
    events = []
    fake_probe_primitives(monkeypatch, events)
    monkeypatch.setattr(worker_module, "local_inventory",
                        lambda *a, **kw: {"modules": ["PrivateMath"], "toolchain": project["lean_toolchain"],
                                          "module_builds": []})

    def verify(verifier, source, signature, **kwargs):
        assert tuple(kwargs["allowed_imports"]) == ("PrivateMath",)
        events.append(("verify", source))
        return VerifyResult(**SUCCESS)

    monkeypatch.setattr(Verifier, "verify", verify)
    with team_server(ProofMeshService(pool.db, pool), tokens) as base, ThreadPoolExecutor(1) as clients:
        route = "/api/verifiers/admission"
        policy = _json(base, route, keys["bob"])
        assert policy["probes"] == config["probes"]
        worker = admitted_worker(base, keys["bob"], "bob-box")
        worker._heartbeat()
        evidence = dict(worker_id=worker.worker_id, tier="basic", baseline_id=policy["baseline_id"],
                        probes={"project": True})
        rejected(400, http, base, route,
                 dict(evidence, probes={"mathlib": True},
                      challenge=_http_challenge(base, keys["bob"], worker.worker_id)), keys["bob"])
        assert worker._claim_session()[1] == "basic"
        source = f"import PrivateMath\n{SOURCE}"
        job = clients.submit(_draft, pool, source, ["PrivateMath"])
        assert worker.run_once(wait_seconds=1)
        assert job.result(timeout=2).ok
        assert ("baseline", project["lean_toolchain"]) in events
        assert ("compile", ("project",)) in events
        # A renamed probe changes the baseline and forces a fresh admission.
        config["probes"] = {"renamed": ["PrivateMath"]}
        pool.admission_policy.write_text(json.dumps(config))
        assert pool.policy().baseline_id != policy["baseline_id"]
        rejected(403, http, base, "/api/verifiers/jobs/claim",
                 dict(worker_id=worker.worker_id, backend="lean", session=worker._grant), keys["bob"])


# --- Host-issued one-time admission challenge (ADM-2) ----------------------------------------

def _registered(pool, member="bob", worker="bob-box"):
    pool.record_heartbeat(worker, member_id=member, trusted=False, backend="lean", worker_version="2.11.0",
                          capabilities=CAPABLE_INVENTORY)
    return dict.fromkeys(POLICY_PROBES, True)


def test_admission_requires_the_host_issued_challenge(pool):
    """Self-reported probe evidence alone is not enough: the Host must have asked."""
    probes = _registered(pool)
    baseline_id = pool.policy().baseline_id
    with pytest.raises(PermissionError, match="Host-issued challenge"):
        pool.admit("bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes)
    # A self-made evidence dict with a made-up id is rejected the same way.
    forged = dict(challenge_id="x" * 43, nonce="y" * 43, source_sha256="0" * 64, ok=True,
                  compiler_checked=True, reported_toolchain=BASELINE["lean_toolchain"])
    with pytest.raises(PermissionError, match="unknown or already used"):
        pool.admit("bob", "bob-box", tier="basic", baseline_id=baseline_id, probes=probes, challenge=forged)


def test_challenge_is_bound_to_baseline_and_tier(pool):
    probes = _registered(pool)
    approved = pool.policy()
    issued = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="basic")
    evidence = _solve(issued, approved.baseline)
    # A basic challenge cannot be replayed to obtain heavy coverage.
    with pytest.raises(PermissionError, match="another baseline or tier"):
        pool.admit("bob", "bob-box", tier="heavy", baseline_id=approved.baseline_id,
                   probes={**probes, **HEAVY_PROBES}, challenge=evidence)
    # A wrong nonce never reaches the tier comparison.
    fresh = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="basic")
    with pytest.raises(PermissionError, match="nonce does not match"):
        pool.admit("bob", "bob-box", tier="basic", baseline_id=approved.baseline_id,
                   probes=probes, challenge=_solve(fresh, approved.baseline, nonce="z" * 43))
    # The challenge belongs to the worker it was issued for.
    _registered(pool, worker="bob-other")
    with pytest.raises(PermissionError, match="issued to another Worker"):
        pool.admit("bob", "bob-other", tier="basic", baseline_id=approved.baseline_id,
                   probes=probes, challenge=_solve(fresh, approved.baseline))


def test_expired_and_replayed_challenges_are_rejected(pool):
    probes = _registered(pool)
    approved = pool.policy()
    stale = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="basic")
    with pool.db.transaction() as conn:
        conn.execute("UPDATE verifier_admission_challenges SET expires_at=0 WHERE challenge_id=?",
                     (stale["challenge_id"],))
    with pytest.raises(PermissionError, match="expired"):
        pool.admit("bob", "bob-box", tier="basic", baseline_id=approved.baseline_id,
                   probes=probes, challenge=_solve(stale, approved.baseline))
    fresh = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="basic")
    evidence = _solve(fresh, approved.baseline)
    assert pool.admit("bob", "bob-box", tier="basic", baseline_id=approved.baseline_id,
                      probes=probes, challenge=evidence)["session"]
    with pytest.raises(PermissionError, match="unknown or already used"):
        pool.admit("bob", "bob-box", tier="basic", baseline_id=approved.baseline_id,
                   probes=probes, challenge=evidence)


def test_challenge_toolchain_must_match_the_baseline(pool):
    """A forged ``--tier heavy`` cannot survive the Host-issued compile probe."""
    probes = _registered(pool)
    approved = pool.policy()
    issued = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="heavy")
    other = _solve(issued, approved.baseline, toolchain="leanprover/lean4:v4.99.0")
    with pytest.raises(PermissionError, match="another Lean toolchain"):
        pool.admit("bob", "bob-box", tier="heavy", baseline_id=approved.baseline_id,
                   probes={**probes, **HEAVY_PROBES}, challenge=other)
    failed = pool.admission_probe("bob", "bob-box", baseline_id=approved.baseline_id, tier="heavy")
    broken = _solve(failed, approved.baseline, ok=False, compiler_checked=False)
    with pytest.raises(PermissionError, match="did not compile"):
        pool.admit("bob", "bob-box", tier="heavy", baseline_id=approved.baseline_id,
                   probes={**probes, **HEAVY_PROBES}, challenge=broken)
    with pool.db.transaction(write=False) as conn:
        assert conn.execute("SELECT count(*) FROM verifier_admissions").fetchone()[0] == 0


def test_worker_compiles_the_host_challenge_and_reports_its_toolchain(pool, monkeypatch):
    keys, tokens = roster(bob="draft_verifier")
    fake_probe_primitives(monkeypatch)
    monkeypatch.setattr(worker_module, "local_inventory", lambda *a, **kw: {"modules": ["Std"],
                                                                          "toolchain": BASELINE["lean_toolchain"]})
    with team_server(ProofMeshService(pool.db, pool), tokens) as base:
        worker = admitted_worker(base, keys["bob"], "bob-box")
        sent = []
        original = worker._post
        monkeypatch.setattr(worker, "_post", lambda path, payload, timeout=10: (
            sent.append(payload) if path == "admission" else None) or original(path, payload, timeout))
        worker._claim_session()
    challenge = sent[0]["challenge"]
    assert challenge["reported_toolchain"] == BASELINE["lean_toolchain"]
    assert challenge["ok"] is True and challenge["compiler_checked"] is True
    assert set(challenge) == {"challenge_id", "nonce", "source_sha256", "ok", "compiler_checked",
                              "reported_toolchain"}
    assert sent[0]["probes"] == dict.fromkeys(POLICY_PROBES, True)


# --- retained verifier coverage ---------------------------------------------------------------

@pytest.mark.parametrize(("code", "message", "expected"), [
    (1, b"Proof.lean:1:0: error: object file '/project/.lake/build/lib/lean/Main.olean' of module Main does not exist", "dependency missing"),
    (124, b"", "time budget"),
    (137, b"some compiler output", "OOM"),
])
def test_infrastructure_errors_are_separate_from_lean_proof_rejections(monkeypatch, code, message, expected):
    from proofmesh import verifier as compiler

    monkeypatch.setattr(Verifier, "resolve_compile_sandbox", lambda self: "none")

    def run(command, *, output, **kwargs):
        output.write(message)
        return code, None

    monkeypatch.setattr(compiler, "run_compiler", run)
    result = Verifier("lean").verify("import Main\n" + SOURCE, SIGNATURE, allow_sorry=True, allowed_imports={"Main"})
    assert not result.ok and result.guard_ok and not result.compiler_checked and expected in result.diagnostic


@pytest.mark.skipif(os.name == "nt", reason="container certificate command uses POSIX shell")
def test_certificate_checks_frozen_statement_exports_dependencies_and_replays(tmp_path, monkeypatch):
    overlay = tmp_path / "selected"
    overlay.mkdir()
    (overlay / "Pinned.olean").touch()
    checker = tmp_path / ".lake/build/bin/checklemma"
    checker.parent.mkdir(parents=True)
    checker.write_text(
        '#!/bin/sh\nset -eu\ntest -f "${LEAN_PATH#*:}/Pinned.olean"\ncase "$1" in\n'
        ' --export-kproof) printf "KPRF\\001%s" "$2" > "$3";;\n'
        ' --check-kproof) test "$(cat "$3")" = True; test "$4" = check; '
        'test "$#" -eq 6; test -s "$5"; test -s "$6";;\n'
        f' *) test "$1" = {MODULE}; test "$(cat "$2")" = True; test "$3" = check; '
        f'test -f "${{LEAN_PATH%%:*}}/{MODULE.replace(".", "/")}.olean"; '
        f'echo "MODULES Main {MODULE}";;\nesac\n', encoding="utf-8")
    lean = tmp_path / "lean"
    lean.write_text('#!/bin/sh\nset -eu\ntest -f "$LEAN_PATH/Pinned.olean"\nwhile [ "$1" != "-o" ]; do shift; done\n'
                    'test -f "$3"; touch "$2"\n', encoding="utf-8")
    for executable in (checker, lean):
        executable.chmod(0o755)
    commands = []

    def run_compiler(command, *, output, **kwargs):
        # The export runs `lake env sh -c ...` in the Worker's own compile domain;
        # execute the same script against the temporary project so the contract is real.
        assert command[:4] == ["lake", "env", "sh", "-c"]
        commands.append(command)
        completed = subprocess.run(["sh", "-c", command[4], *command[5:]], cwd=tmp_path,
                                   env={**os.environ, "PATH": str(tmp_path) + os.pathsep + os.environ["PATH"],
                                        "LEAN_PATH": ""}, stdout=output, stderr=subprocess.STDOUT)
        return completed.returncode, None

    from proofmesh import verifier as compiler

    monkeypatch.setattr(compiler, "run_compiler", run_compiler)
    verifier = Verifier("lean", project_dir=tmp_path, l1_sandbox="none", unsafe_host_l1=True,
                        l1_memory_limit="8g", l2_timeout=90)
    assert verifier.active_sandbox == "none"
    source = f"import Main\n\ntheorem {MODULE} : True := by trivial\n"
    result = goldbach.certificate(verifier, source, MODULE, "True", ["Main"], overlays=[overlay])
    assert result["source_sha256"] == digest(source.encode())
    assert result["dependencies"] == [{"module": "Main", "sha256": digest(goldbach.KPROOF_MAGIC + b"Main")}]
    command, = commands
    assert str(overlay.resolve()) == command[8]
    assert "/proofmesh-in" not in " ".join(command) and "/proofmesh-out" not in " ".join(command)


def test_worker_can_open_session_while_reload_drains(pool):
    from threading import Event, Thread
    from test_v23_invites_and_hot_tokens import request

    keys, tokens = roster(lead="admin", gpu="draft_verifier")
    entered, release = Event(), Event()
    svc = ProofMeshService(pool.db, pool)

    def hold(model_id):
        entered.set()
        assert release.wait(10)
        return {}

    svc.get_model_tiers = hold
    with ProofMeshHTTPServer(("127.0.0.1", 0), svc, tokens=tokens) as host:
        host.reload_configuration = lambda: None
        base = f"http://127.0.0.1:{host.server_port}"
        thread = Thread(target=host.serve_forever, kwargs={"poll_interval": 0.02})
        thread.start()
        try:
            with ThreadPoolExecutor(1) as clients:
                active = clients.submit(request, base, "/api/models/tiers", None, keys["lead"])
                try:
                    assert entered.wait(5)
                    assert request(base, "/api/admin/reload", {}, keys["lead"])[0] == 202
                    route = "/api/verifiers/admission"
                    assert request(base, route, token=keys["gpu"])[0] == 503
                    with pool.db.transaction() as conn:
                        conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at)
                                        VALUES('pending','L1','lean','',?)""", (time.time(),))
                    assert request(base, route, token=keys["lead"])[0] == 403
                    assert _register(base, keys["gpu"], "gpu-box")
                finally:
                    release.set()
                assert active.result()[0] == 200
        finally:
            host.shutdown()
            thread.join()


def test_heavy_inventory_alone_authorizes_l2_and_certificate_claims(tmp_path):
    """P1-B: the deleted ``trusted_module_profiles`` flag must not gate coverage.

    A real heavy Worker reports its tier, its local inventory and its environment
    identity. That is enough for the Host to authorize the L2 and certificate jobs
    that require a profile and specific audited builds -- the queue used to stamp
    ``profile_inventory_at`` only from the removed flag, so both kinds became
    unclaimable and ``has_online_coverage(modules=...)`` stayed false.
    """
    policy = tmp_path / "admission.json"
    _policy(policy)
    with closing(ProofMeshDB(tmp_path / "board")) as db:
        pool = RemoteVerifier(db, "lean", l1_timeout=5, admission_policy=policy)
        baseline_id = pool.policy().baseline_id
        module = "Extension.Real"
        ref = module + "@" + "d" * 64
        environment = "sha256:" + "e" * 64
        capabilities = {
            "toolchain": BASELINE["lean_toolchain"], "kinds": ["L1", "AXIOMS", "L2"],
            "image_tier": "heavy", "modules": [module], "module_builds": [ref],
            "l2_modules": [module], "l2_module_builds": [ref],
            "modules_baseline_id": baseline_id, "l2_modules_baseline_id": baseline_id,
            "certificate_modules": [module], "certificate_module_builds": [ref],
            "local_environment_id": environment,
        }
        pool.record_heartbeat("heavy", member_id="exporter", trusted=True, backend="lean",
                              worker_version="2.12.0", max_concurrency=2, capabilities=capabilities)
        with db.transaction() as conn:
            conn.execute("""INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,
                            merged_source,merge_version,allowed_imports)
                            VALUES('toy','Conjectures.Demo.TeamCertificate','True','[]','lean',?,1,'[]')""",
                         (SOURCE,))
            conn.execute("""INSERT INTO verification_jobs(job_id,kind,backend,source,created_at,trust_tier,
                            baseline_id,required_profile,required_modules,required_imports)
                            VALUES('l2','L2','lean',?,?,'AUTHORITATIVE',?,'heavy',?,'[]')""",
                         (SOURCE, time.time(), baseline_id, json.dumps([ref])))
            conn.execute("""INSERT INTO certificate_jobs(task_id,merge_version,source_sha256,baseline_id,
                            baseline_json,created_at,overlay_modules,required_imports,required_profile,
                            required_modules) VALUES('toy',1,?,?,?,?,'[]','[]','heavy',?)""",
                         (digest(SOURCE.encode()), baseline_id, json.dumps(BASELINE), time.time(),
                          json.dumps([ref])))
            stored = json.loads(conn.execute(
                "SELECT capabilities FROM verifier_workers WHERE worker_id='heavy'").fetchone()[0])
        # No deprecated field was injected, and the stamp still comes from the report.
        assert "trusted_module_profiles" not in stored and stored["profile_inventory_at"] > 0
        grant = _admit(pool, "exporter", "heavy", tier="heavy", baseline_id=baseline_id,
                       probes=dict(dict.fromkeys(POLICY_PROBES, True), **HEAVY_PROBES))
        # A statically trusted Worker claims verification work with its own token...
        l2 = pool.claim_job("heavy", member_id="exporter", trusted=True, backend="lean",
                            kinds=["L2"])["job"]
        assert l2 is not None and (l2["kind"], l2["required_profile"], l2["required_modules"]) == (
            "L2", "heavy", [ref])
        # ...and needs the heavy admission grant for the certificate lane.
        certificate = pool.certificates.claim("heavy", member_id="exporter", session=grant["session"])["job"]
        assert certificate is not None and (certificate["required_profile"],
                                            certificate["required_modules"]) == ("heavy", [ref])
        # ``service.create_task`` refuses to enqueue when this is false, so the same
        # evidence has to satisfy the pre-dispatch coverage check.
        with db.transaction(write=False) as conn:
            for kind in ("L1", "L2"):
                assert pool.has_online_coverage(conn, kind=kind, baseline_id=baseline_id, profile="heavy",
                                                modules=[ref], fresh=True), kind
