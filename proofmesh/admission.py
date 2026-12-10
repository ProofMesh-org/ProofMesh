"""Host policy and short-lived grants for admitted verifier instances.

The single-container model makes the verifier image itself the sandbox: the
Worker runs inside the deployment's own image and the Host no longer maintains
an image whitelist.  Admission therefore proves *environment facts* that the
Worker can check in place -- the pinned Lean toolchain, the Lake manifest and
compiled probes -- and derives the covered kinds (L1/AXIOMS/L2/CERTIFICATE)
from the tier the Worker reports plus the probe evidence it returns.
"""

import hashlib
import json
import re
import secrets
import sys
from pathlib import Path
from urllib.parse import urlsplit


SHA256 = re.compile(r"[a-f0-9]{64}")
COMMIT = re.compile(r"[a-f0-9]{40}")
# Kept for the operator-only commands and remaining image tooling while the
# execution layer migrates to in-place compilation.
IMAGE = re.compile(r"[a-z0-9][a-z0-9./:_-]{0,254}@sha256:[a-f0-9]{64}")
TOOLCHAIN = re.compile(r"leanprover/lean4:v[0-9]+\.[0-9]+\.[0-9]+(?:-rc[0-9]+)?")
WORKER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}")
MEMBER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,31}")
BASELINE_FIELDS = {"lean_toolchain": TOOLCHAIN, "lake_manifest_sha256": SHA256}
PROJECT_REVISION = "project_revision"
PROBE_MODULE = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*")
MODULE_BUILD = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*@[a-f0-9]{64}")
TIERS = ("basic", "heavy")
# The image tier decides which job kinds an admitted Worker may take (REF-9).
HEAVY_ONLY_KINDS = frozenset(("L2", "CERTIFICATE"))
POLICY_FIELDS = frozenset(("baseline", "probes", "session_seconds"))
# The four operator whitelist mechanisms (DEL-16) plus the image whitelist they
# were derived from are gone: the deployment decides the image, the probes
# decide the environment.  They stay *readable* for one release so an existing
# policy file does not break on upgrade; the next major release rejects them.
DEPRECATED_POLICY_FIELDS = {
    "images": "the image whitelist was removed; the Worker image is the deployment environment",
    "image_profiles": "image profiles were replaced by the Worker tier and the admission probes",
    "image_profiles_version": "image profiles were replaced by the Worker tier and the admission probes",
    "profiles": "image profiles were replaced by the Worker tier and the admission probes",
    "worker_bindings": "worker bindings were removed; admission is granted from probe evidence",
    "revoked_images": "image revocation was removed with the image whitelist",
    "advanced_workers": "advanced worker overrides were removed; the tier and probes decide coverage",
}
# Legacy admission tiers are accepted for one release so a Host and a Worker can
# be upgraded separately.  New Workers report basic/heavy only.
LEGACY_TIERS = {"shared": "basic", "advanced": "heavy"}
# One-time Host-issued admission challenges: the Worker has to compile the Host's
# own probe, so a claimed tier can no longer be self-asserted or replayed.
ADMISSION_CHALLENGE_TTL = 300
CHALLENGE_EVIDENCE_KEYS = frozenset(
    ("challenge_id", "nonce", "source_sha256", "ok", "compiler_checked", "reported_toolchain"))

_WARNED: set[str] = set()


def deprecation_warning(target, message):
    """Report one deprecated setting once per process on stderr."""
    if target in _WARNED:
        return
    _WARNED.add(target)
    print(f"proofmesh: deprecation warning: {message} (removed in the next major release)",
          file=sys.stderr)



def validate_host_url(url, *, secure_for=None):
    parsed = urlsplit(url)
    if parsed.scheme not in ("http", "https") or not parsed.hostname or parsed.username is not None:
        raise ValueError("expected an HTTP(S) Host URL")
    if secure_for and parsed.scheme == "http" and parsed.hostname not in ("localhost", "127.0.0.1", "::1"):
        raise ValueError(f"{secure_for} requires an HTTPS Host or local loopback")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def fingerprint(baseline):
    return digest(json.dumps(baseline, sort_keys=True, separators=(",", ":")).encode())


def _names(value, pattern, name):
    if not isinstance(value, list) or any(not isinstance(item, str) or not pattern.fullmatch(item) for item in value):
        raise ValueError(f"invalid verifier policy {name}")
    return frozenset(value)


def parse_probes(value):
    if not isinstance(value, dict) or not value:
        raise ValueError("custom verifier probes must be a non-empty mapping of names to import lists")
    for name, imports in value.items():
        if name in HEAVY_ONLY_KINDS or name == "kproof" or not WORKER.fullmatch(name):
            raise ValueError("invalid custom verifier probe name")
        if not _names(imports, PROBE_MODULE, "probe imports"):
            raise ValueError("custom verifier probes require at least one import")
    return value


def normalize_tier(tier):
    """Return basic/heavy, accepting the legacy shared/advanced names once."""
    if not isinstance(tier, str):
        raise PermissionError("verifier tier is not authorized")
    tier = LEGACY_TIERS.get(tier, tier)
    if tier not in TIERS:
        raise PermissionError("verifier tier is not authorized")
    return tier


def required_probes(policy_probes, tier):
    """Probe names the Host demands for one tier (REF-9)."""
    required = set(policy_probes)
    if normalize_tier(tier) == "heavy":
        required |= HEAVY_ONLY_KINDS
    return required


class AdmissionPolicy:
    def __init__(self, path):
        data = json.loads(Path(path).read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            raise ValueError("verifier policy requires a JSON object")
        retired = sorted(data.keys() & DEPRECATED_POLICY_FIELDS.keys())
        for field in retired:
            deprecation_warning(
                f"policy:{field}",
                f"verifier policy field {field!r} is ignored: {DEPRECATED_POLICY_FIELDS[field]}")
        unknown = data.keys() - POLICY_FIELDS - DEPRECATED_POLICY_FIELDS.keys()
        if unknown:
            raise ValueError("unsupported verifier policy fields: " + ", ".join(sorted(unknown)))
        if not {"baseline", "probes"} <= data.keys():
            raise ValueError("verifier policy requires baseline and probes")
        baseline = data["baseline"]
        fields = {**BASELINE_FIELDS, PROJECT_REVISION: COMMIT}
        if (not isinstance(baseline, dict) or baseline.keys() != fields.keys()
                or any(not isinstance(baseline[key], str) or not pattern.fullmatch(baseline[key])
                       for key, pattern in fields.items())):
            raise ValueError("invalid verifier baseline")
        self.baseline = baseline
        self.probes = parse_probes(data["probes"])
        self.baseline_id = fingerprint(dict(baseline=baseline, probes=self.probes))
        self.ttl = data.get("session_seconds", 3600)
        if type(self.ttl) is not int or not 60 <= self.ttl <= 86400:
            raise ValueError("session_seconds must be between 60 and 86400")
        # Transitional attributes: the certificate layer still reads this version
        # while the execution layer moves to tier/probe coverage.  The image
        # whitelist and the per-Worker advanced overrides are inert metadata.
        self.version = fingerprint(data)
        self.images = frozenset()
        self.revoked = frozenset()
        self.worker_bindings = {}

    def describe(self, member_id, worker_id=None):
        return dict(baseline=self.baseline, baseline_id=self.baseline_id,
                    probes=self.probes, session_seconds=self.ttl)

    def authorized_environment(self, worker_id, member_id, capabilities, *, kind="L1"):
        """Derive coverage from the reported tier and the live local inventory.

        The probe evidence admits the environment; heartbeat inventory only
        narrows what the Worker can actually serve.  A basic Worker never
        covers L2 or certificate work (REF-9).
        """
        if kind not in ("L1", "AXIOMS", "L2", "CERTIFICATE"):
            raise ValueError("invalid verifier kind")
        tier = capabilities.get("image_tier")
        if tier not in TIERS:
            return None
        if kind in HEAVY_ONLY_KINDS and tier != "heavy":
            return None
        field = "l2_modules" if kind == "L2" else "modules"
        modules = capabilities.get(field)
        if not isinstance(modules, list):
            return None
        live = capabilities.get("l2_module_builds" if kind == "L2" else "module_builds", ())
        if not isinstance(live, (list, tuple)):
            return None
        # Coverage is expressed in audited build refs (``Module@sha256``): a Worker
        # may only serve the exact builds its own inventory reported.
        available = sorted({ref for ref in live
                            if isinstance(ref, str) and ref.partition("@")[0] in modules})
        return dict(profile=tier, modules=available,
                    baseline_id=self.baseline_id, image=None)

    def has_current_grant(self, conn, member_id, worker_id, now):
        grants = conn.execute("""SELECT 1 FROM verifier_admissions
            WHERE member_id=? AND worker_id=? AND baseline_id=? AND expires_at>?""",
                              (member_id, worker_id, self.baseline_id, now))
        return grants.fetchone() is not None

    def admission_probe(self, conn, *, member_id, worker_id, baseline_id, tier, now):
        """Issue one one-time, Host-initiated admission challenge.

        The challenge binds the grant request to this member, this Worker, the
        approved baseline and the requested tier, and carries a probe the Worker
        has to compile where it runs.  The Host compiles nothing itself: it only
        accepts evidence stamped with the nonce it just issued, which makes a
        self-asserted ``--tier heavy`` unrepeatable.
        """
        tier = normalize_tier(tier)
        if baseline_id != self.baseline_id:
            raise PermissionError("verifier baseline is not approved")
        worker = conn.execute("SELECT member_id,backend FROM verifier_workers WHERE worker_id=?",
                              (worker_id,)).fetchone()
        if worker is None or worker["member_id"] != member_id or worker["backend"] != "lean":
            raise PermissionError("Lean worker must register before admission")
        challenge_id = secrets.token_urlsafe(32)
        nonce = secrets.token_urlsafe(32)
        declaration = "proofMeshAdmission_" + digest(nonce.encode())[:16]
        imports = sorted({module for modules in self.probes.values() for module in modules})
        source = "".join(f"import {module}\n" for module in imports) + f"\ntheorem {declaration} : True := by trivial\n"
        probe = dict(source=source, source_sha256=digest(source.encode()), declaration=declaration,
                     allowed_imports=imports)
        expires_at = now + ADMISSION_CHALLENGE_TTL
        conn.execute("DELETE FROM verifier_admission_challenges WHERE expires_at<=?", (now,))
        conn.execute("""INSERT INTO verifier_admission_challenges(
            challenge_id,nonce,member_id,worker_id,baseline_id,tier,probe,expires_at,consumed_at)
            VALUES(?,?,?,?,?,?,?,?,NULL)""",
                     (challenge_id, nonce, member_id, worker_id, baseline_id, tier, json.dumps(probe), expires_at))
        return dict(challenge_id=challenge_id, nonce=nonce, tier=tier, baseline_id=baseline_id,
                    expires_at=expires_at, probe=probe)

    def _consume_admission_challenge(self, conn, challenge, *, member_id, worker_id, tier, baseline_id, now):
        """Validate and burn the Host-issued challenge carried by an admission request."""
        if not isinstance(challenge, dict) or set(challenge) != CHALLENGE_EVIDENCE_KEYS:
            raise PermissionError("verifier admission requires the Host-issued challenge evidence")
        row = conn.execute("SELECT * FROM verifier_admission_challenges WHERE challenge_id=?",
                           (challenge["challenge_id"],)).fetchone()
        if row is None or row["consumed_at"] is not None:
            raise PermissionError("verifier admission challenge is unknown or already used")
        if (row["member_id"], row["worker_id"]) != (member_id, worker_id):
            raise PermissionError("verifier admission challenge was issued to another Worker")
        if (row["baseline_id"], row["tier"]) != (baseline_id, tier):
            raise PermissionError("verifier admission challenge is bound to another baseline or tier")
        if not now < row["expires_at"]:
            raise PermissionError("verifier admission challenge has expired")
        if challenge["nonce"] != row["nonce"]:
            raise PermissionError("verifier admission challenge nonce does not match")
        probe = json.loads(row["probe"])
        if challenge["source_sha256"] != probe.get("source_sha256"):
            raise PermissionError("verifier admission challenge probe does not match the issued source")
        if challenge["ok"] is not True or challenge["compiler_checked"] is not True:
            raise PermissionError("verifier admission challenge probe did not compile")
        if challenge["reported_toolchain"] != self.baseline["lean_toolchain"]:
            raise PermissionError("verifier admission challenge reported another Lean toolchain")
        conn.execute("UPDATE verifier_admission_challenges SET consumed_at=? WHERE challenge_id=?",
                     (now, row["challenge_id"]))

    def challenge(self, conn, *, member_id, worker_id, baseline_id, image=None, now):
        """Issue a short-lived, one-time re-admission challenge after a member circuit cooldown.

        The nonce binds the fresh compile to this member's circuit.  ``image``
        is accepted for the still-unmigrated HTTP route and ignored: admission
        no longer depends on an image digest.
        """
        circuit = conn.execute("SELECT * FROM verifier_member_circuits WHERE member_id=?", (member_id,)).fetchone()
        if not circuit or not circuit["probe_pending"] or now < (circuit["cooldown_until"] or 0):
            return None
        nonce = secrets.token_urlsafe(32)
        declaration = "proofMeshAdmission_" + digest(nonce.encode())[:16]
        imports = sorted({module for modules in self.probes.values() for module in modules})
        source = "".join(f"import {module}\n" for module in imports) + f"\ntheorem {declaration} : True := by trivial\n"
        probe = dict(source=source, source_sha256=digest(source.encode()), declaration=declaration,
                     baseline_id=baseline_id, allowed_imports=imports)
        challenge_hash = digest(json.dumps([nonce, member_id, circuit["tripped_at"], baseline_id]).encode())
        conn.execute("""UPDATE verifier_member_circuits SET challenge_id=?,challenge_hash=?,challenge_expires_at=?,
            challenge_probe=? WHERE member_id=?""", (nonce, challenge_hash, now + 300, json.dumps(probe), member_id))
        return dict(challenge_id=nonce, challenge_expires_at=now + 300, probe=probe)

    @staticmethod
    def _check_probes(probes, required):
        if not isinstance(probes, dict) or not required <= probes.keys():
            return False
        return all(probes[name] is True for name in required)

    def _challenge_evidence(self, circuit, challenge_id, probes, baseline_id):
        if not isinstance(challenge_id, str) or challenge_id != circuit["challenge_id"]:
            return False
        expected = digest(json.dumps([challenge_id, circuit["member_id"], circuit["tripped_at"], baseline_id]).encode())
        if expected != circuit["challenge_hash"]:
            return False
        try:
            probe = json.loads(circuit["challenge_probe"] or "{}")
        except (TypeError, ValueError):
            probe = {}
        evidence_keys = {"nonce", "source_sha256", "ok", "compiler_checked", "execution_class"}
        return (isinstance(probes, dict) and set(probes) == evidence_keys
                and probes["nonce"] == challenge_id
                and probes["source_sha256"] == probe.get("source_sha256")
                and probes["ok"] is True and probes["compiler_checked"] is True
                and probes["execution_class"] is None)

    def _clear_circuit(self, conn, member_id):
        conn.execute("""UPDATE verifier_member_circuits SET probe_pending=0,confirmed_divergences=0,
            cooldown_until=NULL,tripped_at=NULL,reason=NULL,attempts='[]',env_faults='[]',
            challenge_id=NULL,challenge_hash=NULL,challenge_expires_at=NULL,challenge_probe=NULL WHERE member_id=?""",
                     (member_id,))
        conn.execute("""UPDATE verifier_consistency SET probe_pending=0,confirmed_divergences=0,
            cooldown_until=NULL,tripped_at=NULL,reason=NULL,attempts='[]' WHERE member_id=?""", (member_id,))

    def issue(self, conn, *, member_id, worker_id, tier, baseline_id, probes, now, challenge=None,
              challenge_id=None, image=None):
        if not member_id:
            raise PermissionError("admission requires a member-scoped verifier token")
        tier = normalize_tier(tier)
        if baseline_id != self.baseline_id:
            raise PermissionError("verifier baseline is not approved")
        owner = conn.execute("SELECT member_id,backend FROM verifier_workers WHERE worker_id=?",
                             (worker_id,)).fetchone()
        if owner is None or owner["member_id"] != member_id or owner["backend"] != "lean":
            raise PermissionError("Lean worker must register before admission")
        required = required_probes(self.probes, tier)
        self._consume_admission_challenge(conn, challenge, member_id=member_id, worker_id=worker_id,
                                          tier=tier, baseline_id=baseline_id, now=now)
        circuit = conn.execute("SELECT * FROM verifier_member_circuits WHERE member_id=?", (member_id,)).fetchone()
        if circuit and circuit["cooldown_until"] is not None:
            if now < circuit["cooldown_until"]:
                raise PermissionError("shared verifier circuit cooldown has not expired")
            if not (circuit["probe_pending"] and self._challenge_evidence(circuit, challenge_id, probes, baseline_id)
                    and now < (circuit["challenge_expires_at"] or 0)):
                # A fresh full probe round is the replacement for a stale nonce:
                # the Worker proves the environment again instead of being locked out.
                if not self._check_probes(probes, required):
                    raise ValueError("required verifier probes did not pass")
            self._clear_circuit(conn, member_id)
        elif not self._check_probes(probes, required):
            raise ValueError("required verifier probes did not pass")
        session = secrets.token_urlsafe(32)
        expires = now + self.ttl
        conn.execute("""DELETE FROM verifier_admissions WHERE expires_at<=? OR (
            member_id=? AND worker_id=? AND NOT EXISTS (
                SELECT 1 FROM verification_jobs WHERE status='CLAIMED' AND worker_admission=verifier_admissions.token_hash
            ) AND NOT EXISTS (
                SELECT 1 FROM certificate_jobs WHERE status='CLAIMED' AND worker_admission=verifier_admissions.token_hash
            ))""", (now, member_id, worker_id))
        conn.execute("""INSERT INTO verifier_admissions(token_hash,member_id,worker_id,tier,baseline_id,expires_at)
                        VALUES(?,?,?,?,?,?)""",
                     (digest(session.encode()), member_id, worker_id, tier, baseline_id, expires))
        return dict(session=session, expires_at=expires, server_time=now, tier=tier)

    def authorize(self, conn, session, member_id, worker_id, now, *, claiming=False, advanced=False):
        if not isinstance(session, str) or not re.fullmatch(r"[A-Za-z0-9_-]{43}", session) or not member_id:
            raise PermissionError("invalid verifier admission session")
        key = digest(session.encode())
        row = conn.execute("""SELECT * FROM verifier_admissions
                             WHERE token_hash=? AND member_id=? AND worker_id=? AND expires_at>?""",
                           (key, member_id, worker_id, now)).fetchone()
        if (row is None
                or claiming and row["baseline_id"] != self.baseline_id
                or advanced and row["tier"] != "heavy"):
            raise PermissionError("verifier admission session is expired or unauthorized")
        return row
