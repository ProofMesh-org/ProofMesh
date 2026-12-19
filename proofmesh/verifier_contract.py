"""Pure verification result types, constants, and diagnostic classification.

This module is the dependency-light seam between Host queue/admission code and
local Lean compilation.  It must not import ``proofmesh.verifier``,
``proofmesh.verifier_pool``, ``proofmesh.db``, or ``proofmesh.service``.
"""

import re
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import asdict, dataclass

from .guard import (_IMPORT_LINE_RE, check_lean_source, normalize_sublemma_hygiene, signature_present,
                    visible_source)


RESULT_TIMING_FIELDS = ("queue_wait_ms", "container_startup_ms", "lean_compile_ms")
RESULT_EXECUTION_FIELDS = (
    "execution_class",
    "retryable",
    "counts_toward_job_outcome",
    "suggested_action",
    "resource_limits",
)
RESULT_FAILURE_FIELDS = ("failure_stage", "failure_source")
FAILURE_ORIGINS = {"dependency_load": "lean_object", "launcher": "lake"}
NO_VERIFIER_CAPACITY = "No verifier capacity: worker environment fault"
EXECUTION_CLASSES = ("LEAN_DIAG", "RESOURCE_LIMIT", "ENV_FAULT", "TRANSPORT")
STANDARD_AXIOMS = {"propext", "Classical.choice", "Quot.sound"}
LEAN_OPTIONS = ["-DmaxHeartbeats=400000", "-DautoImplicit=false"]
DECLARATION_NAME = r"[A-Za-z][\w]*(?:\.[A-Za-z][\w]*)*"
MAX_DIAGNOSTIC_CHARS = 4096

_diagnostic_paths = ContextVar("lean_diagnostic_paths", default=None)


@contextmanager
def capture_diagnostic_paths():
    paths = set()
    token = _diagnostic_paths.set(paths)
    try:
        yield paths
    finally:
        _diagnostic_paths.reset(token)


def resolve_audit_target(source, signature, *, backend, l2, allow_sorry, target_module, audit_target):
    """Resolve the effective axiom-audit declaration identically for local and remote checks."""
    if l2 and target_module:
        audit_target = target_module
    errors = []
    if (backend == "lean" or l2) and not allow_sorry and audit_target is None:
        declaration = re.match(r"theorem ([A-Za-z][\w]*(?:\.[A-Za-z][\w]*)*)(?=\s)", signature or "")
        if declaration:
            audit_target = declaration[1]
            if audit_target == "goal":
                visible = visible_source(source)
                matches = re.findall(r"^\s*namespace\s+(ProofMesh\.Node_[A-Za-z0-9_]+)\s*$", visible or "", re.M)
                if len(matches) == 1:
                    audit_target = f"{matches[0]}.goal"
                elif len(matches) > 1:
                    errors.append("ambiguous ProofMesh.Node namespace; pass explicit audit_target")
        else:
            errors.append("strict verification requires an audit target or a frozen theorem signature")
    return audit_target, errors


@dataclass
class VerifyResult:
    ok: bool
    guard_ok: bool
    errors: list[str]
    lean_error_digest: str
    verifiable_fact: str
    duration_ms: int
    peak_rss_mb: float | None
    backend: str
    compiler_checked: bool
    diagnostic: str = ""
    queue_wait_ms: int | None = None
    container_startup_ms: int | None = None
    lean_compile_ms: int | None = None
    # A host-only routing outcome, outside the serialized compiler verdict.
    environment_unavailable = False
    verification_pending = False
    # Execution-axis classification is assigned by the Host or local verifier. It is
    # deliberately separate from ``failure_class``, which describes the mathematical
    # reason a contributor chose to change approach.
    execution_class: str | None = None
    retryable: bool = False
    counts_toward_job_outcome: bool = True
    suggested_action: str = ""
    resource_limits: dict | None = None
    failure_stage: str | None = None
    failure_source: str | None = None
    cache_hit: bool = False

    @classmethod
    def failure(cls, backend, message):
        return cls(False, True, [message], message[:300], "", 0, None, backend, False, message)

    def receipt(self, *, provenance=False):
        payload = asdict(self)
        if not provenance:
            # These receipts are also read by an older Host after a rollback.
            for field in RESULT_FAILURE_FIELDS:
                del payload[field]
        return payload


LEAN_ERROR = re.compile(r"^(?:([^\r\n]+?\.lean):(\d+):\d+: )?error: ?([^\r\n]*)\r?$", re.M)
LEAN_DIAGNOSTIC_HEADER = re.compile(
    r"^(?:([^\r\n]+?\.lean):(\d{1,9}):\d+: )?(error|warning|info)(?=[: (])", re.M,
)
LEGACY_TEMP_CANDIDATE = re.compile(
    r"(?:/(?:tmp|var/tmp)|/(?:private/)?var/folders/[^/]+/[^/]+/T|[a-z]:/.+/temp)"
    r"/tmp[a-z0-9_]{8}/Proof\.lean", re.I,
)
OLEAN_PATH = r"[^'\r\n]+\.olean(?:\.(?:private|server))?"
MISSING_OBJECT = re.compile(rf"object file '({OLEAN_PATH})' of module ({DECLARATION_NAME}) does not exist")
UNREADABLE_OBJECT = re.compile(rf"(?:failed|unable|cannot) to (?:read|open|load|map) file '({OLEAN_PATH})'[,:] .+")


def lean_error_context(diagnostic, source):
    """Lean reports import failures before elaborating the first command."""
    errors = list(LEAN_ERROR.finditer(diagnostic.removeprefix("verifier dependency missing: ")))
    imports = {}
    if source is not None:
        for line_no, line in enumerate((visible_source(source) or "").splitlines(), 1):
            if match := _IMPORT_LINE_RE.fullmatch(line):
                imports[line_no] = match[1]
            elif line.strip():
                break
        for error in errors:
            if error[2] and is_proof_diagnostic(error) and int(error[2]) not in imports:
                return error, imports, True
    return errors[0] if errors else None, imports, False


def is_proof_diagnostic(error):
    return error[1].replace("\\", "/").rsplit("/", 1)[-1].lower() == "proof.lean"


def dependency_object_failure(error, imports, in_body):
    if not error or in_body or (error[2] and (not is_proof_diagnostic(error) or int(error[2]) not in imports)):
        return False
    missing = MISSING_OBJECT.fullmatch(error[3])
    match = missing or UNREADABLE_OBJECT.fullmatch(error[3])
    if not match:
        return False
    path = match[1].replace("\\", "/").removesuffix(".private").removesuffix(".server")
    # Accept a direct import's object, or an object in a compiler search root
    # (including transitive dependencies). The remote Host cannot stat worker paths.
    if missing and not ("/" + path).endswith("/" + missing[2].replace(".", "/") + ".olean"):
        return False
    return (bool(re.search(r"/(?:lib/lean|overlays/[0-9a-f]+)(?:/[^/]+)+\.olean$", path))
            or any(("/" + path).endswith("/" + module.replace(".", "/") + ".olean")
                   for module in imports.values()))


def direct_import_missing_object(error, imports, in_body):
    """Return the module only when Lean names an object for a direct source import."""
    if not error or in_body or not error[2] or int(error[2]) not in imports:
        return None
    missing = MISSING_OBJECT.fullmatch(error[3])
    if missing is None or missing[2] != imports[int(error[2])]:
        return None
    if missing[1].endswith((".olean.private", ".olean.server")):
        return None
    return missing[2]


def apply_execution_class(result, *, force=False, source=None):
    """Attach the server-owned execution classification to a verification result."""
    if result.ok:
        result.execution_class = None
        result.retryable = False
        result.counts_toward_job_outcome = True
        result.suggested_action = ""
        result.failure_stage = result.failure_source = None
        return result

    classified = result.execution_class is not None and not force
    if classified and (result.execution_class != "ENV_FAULT" or result.failure_stage or source is None):
        return result

    diagnostic = result.diagnostic or "\n".join(result.errors) or result.lean_error_digest
    error, imports, in_body = lean_error_context(diagnostic, source)
    if (in_body and int(error[2]) <= len(source.splitlines())
            and diagnostic.startswith("verifier dependency missing: ")):
        # v2.12.0 could suppress compiler evidence based on the text of a body diagnostic.
        result.compiler_checked = True
    text = "\n".join([result.diagnostic or "", result.lean_error_digest or "", *result.errors]).lower()
    package_dirs = {part.lower() for part in re.findall(
        r"/packages/([^/\s']+)/\.lake/build/lib/lean", text)}
    missing_modules = {part.lower() for part in re.findall(
        r"no directory '([^']+)' or file '\1\.olean' in the search path entries", text)}
    unknown_import = bool(error and not in_body and re.fullmatch(r"unknown module prefix '[^']+'", error[3]))
    unbuilt_dependency = unknown_import and bool(package_dirs & missing_modules)
    if dependency_object_failure(error, imports, in_body):
        result.failure_stage = "dependency_load"
    elif not result.compiler_checked and re.search(r"^error: .*\blake(?:file\.(?:lean|toml)|-manifest\.json)\b", text, re.M):
        result.failure_stage = "launcher"
    result.failure_source = FAILURE_ORIGINS.get(result.failure_stage)
    retryable = False
    recovered_warning = False
    cgroup_oom = (result.resource_limits or {}).get("compile_cgroup_oom_kill")
    resource_failure = (re.search(r"\boom\b|\bexit(?:ed(?: with)?(?: code| status)?| code| status)?[ :=]+(?:124|137|143)\b", text)
                        or any(marker in text for marker in (
                            "out of memory", "oomkilled", "cgroup kill", "killed by cgroup", "memory limit",
                            "resource limit", "exceeded its sandbox time budget", "timed out after",
                            "timeout expired", "time limit exceeded", "resourcelimit",
                            "failed to create thread")))
    if not result.guard_ok or (in_body and result.compiler_checked and not result.failure_stage and not cgroup_oom):
        execution_class = "LEAN_DIAG"
        action = "Revise the Lean proof using the attached compiler diagnostic."
    elif cgroup_oom or resource_failure or (not result.compiler_checked and result.execution_class == "RESOURCE_LIMIT"):
        execution_class = "RESOURCE_LIMIT"
        retryable = True
        action = "Retry on a larger verifier tier, or split and simplify the proof."
    elif result.failure_stage:
        execution_class = "ENV_FAULT"
        retryable = True
        action = "Retry on another verifier worker; this attempt is an environment fault."
    elif (not result.compiler_checked and result.execution_class == "TRANSPORT") or any(marker in text for marker in (
            "http 499", "http error 499", "connection reset", "connection refused",
            "connection aborted", "broken pipe", "transport error", "transport failure",
            "remote end closed", "remote verifier closed", "remote verification timed out",
            "verification lease revoked", "no verifier completed job in time")):
        execution_class = "TRANSPORT"
        retryable = True
        action = "Retry the same request after a short backoff."
    elif any(marker in text for marker in (
            "no space left on device", "errno 28", "no such image", "image not found", "cannot connect to the docker daemon",
            "missing verifier executable", "launcher exited without observable lean execution",
            "no online verifier supports", "no compatible online",
            "configured verifier image is not allowed",
            "remote l2 is disabled", "module build failed",
            "missing or malformed lean axiom report", "toolkit preflight did not complete")) or unbuilt_dependency or (
                not result.compiler_checked and any(marker in text for marker in (
                    "verifier dependency missing:", "unknown module prefix", ".olean", "lakefile",
                    "lake-manifest.json", "manifest unknown", "docker: error", "permission denied",
                    "no such file or directory", "failed to launch", "compiler process exited with code"))):
        execution_class = "ENV_FAULT"
        retryable = True
        action = "Retry on another verifier worker; this attempt is an environment fault."
    elif (result.compiler_checked or result.backend == "mock"
          or (recovered_warning := _legacy_truncated_warnings(result, source, imports))):
        execution_class = "LEAN_DIAG"
        action = "Revise the Lean proof using the attached compiler diagnostic."
    else:
        # Older clients do not carry execution-stage evidence beyond this flag.
        execution_class = "ENV_FAULT"
        retryable = True
        action = "Retry on another verifier worker; the compiler did not produce a verdict."

    if classified and not recovered_warning:
        return result
    result.compiler_checked = result.compiler_checked or recovered_warning
    result.execution_class = execution_class
    result.retryable = retryable
    result.counts_toward_job_outcome = execution_class == "LEAN_DIAG"
    result.suggested_action = action
    if not result.counts_toward_job_outcome:
        result.verifiable_fact = ""
    return result


def _legacy_truncated_warnings(result, source, imports):
    """Recognize the 2.12–2.14 receipt format using the leased source."""
    if source is None or result.execution_class not in (None, "ENV_FAULT") or result.failure_source:
        return False
    fields = (result.diagnostic, *result.errors)
    capped = next((field for field in fields if len(field) == MAX_DIAGNOSTIC_CHARS), "")
    first = LEAN_DIAGNOSTIC_HEADER.match(capped)
    if not first or not first[1] or any(field and not LEAN_DIAGNOSTIC_HEADER.match(field) for field in fields):
        return False
    path = first[1].replace("\\", "/")
    if path.lower() not in {"proof.lean", "/proof.lean", "/tmp/proof.lean"} and not LEGACY_TEMP_CANDIDATE.fullmatch(path):
        return False
    lines = (visible_source(source) or "").splitlines()
    body_start = next((i for i, line in enumerate(lines, 1) if i not in imports and line.strip()), len(lines) + 1)
    return all(match[3] in ("warning", "info") and match[1]
               and match[1].replace("\\", "/") == path and body_start <= int(match[2]) <= len(lines)
               for field in fields for match in LEAN_DIAGNOSTIC_HEADER.finditer(field))


def prepare_source(source, signature, allow_sorry, target_module, allowed_imports, l2, audit_target):
    """Use identical static checks before local compilation or remote dispatch."""
    source = source if l2 or (audit_target and signature is None) else normalize_sublemma_hygiene(source)
    guard = check_lean_source(source, allowed_imports=set(allowed_imports or ()), target_module=target_module,
                              forbid_global_simp=True, allow_sorry=allow_sorry,
                              single_file=not (l2 or (signature is None and audit_target == target_module)))
    errors = list(guard.errors)
    if guard.ok and signature is not None and not signature_present(source, signature):
        errors.append("expected exactly one frozen theorem signature")
    if audit_target is not None and not re.fullmatch(DECLARATION_NAME, audit_target):
        errors.append("invalid target theorem name")
    return source, guard, errors


class VerificationChecks:
    def module_pins(self, conn, allowed_imports):
        return {}

    def template_environment_error(self, conn, imports):
        return None  # The local compiler resolves its own imports during elaboration.

    def verify_template(self, source, signature, *, target_module, allowed_imports):
        return apply_execution_class(self._check(source, signature, True, target_module, allowed_imports, l2=False),
                                     source=source)

    def verify(self, source, expected_signature, *, allow_sorry=False, target_module=None, allowed_imports=None, audit_target=None):
        return apply_execution_class(self._check(
            source, expected_signature, allow_sorry, target_module, allowed_imports, l2=False,
            audit_target=audit_target if self.backend == "lean" and not allow_sorry else None), source=source)

    def preflight(self, source, expected_signature, *, target_module=None, allowed_imports=None):
        return apply_execution_class(
            self._check(source, expected_signature, False, target_module, allowed_imports, l2=True), source=source)

    def check_axioms(self, source, target_theorem, *, allowed_imports=None):
        if not isinstance(target_theorem, str) or not target_theorem:
            raise ValueError("expected target theorem name")
        if self.backend != "lean":
            raise ValueError("axiom audit requires Lean")
        return apply_execution_class(self._check(
            source, None, False, target_theorem, allowed_imports, l2=False, audit_target=target_theorem), source=source)
