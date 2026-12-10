"""Run the pinned Goldbach compiler and certificate checker in disposable containers."""

import base64
import hashlib
import re
import tempfile
from pathlib import Path

from .admission import PROBES, digest
from .goldbach_contract import DEPENDENCY, KPROOF_MAGIC, MAX_KPROOF_BYTES
from .guard import check_lean_source
from .verifier import LEAN_OPTIONS
from .verifier_environment import compile_probes, run_container, verify_image_baseline


COMMUNITY_PROBE = "Conjectures.Demo.ProofMeshBaseline"
CERT_MODULE = re.compile(r"Conjectures\.[A-Z][A-Za-z0-9]*\.[A-Z][A-Za-z0-9]*")


_CERTIFICATE = """
set -eu
umask 022
module=$1
relative=$2
overlays=$3
shift 3
if [ -n "$overlays" ]; then export LEAN_PATH="$overlays${LEAN_PATH:+:$LEAN_PATH}"; fi
build=/tmp/proofmesh-build
mkdir -p "$build/$(dirname "$relative")"
cp /proofmesh-in/source.lean "$build/$relative.lean"
lean "$@" -R "$build" -o "$build/$relative.olean" "$build/$relative.lean"
export LEAN_PATH="$build${LEAN_PATH:+:$LEAN_PATH}"
checker=.lake/build/bin/checklemma
statement=/proofmesh-in/statement.txt
if ! "$checker" "$module" "$statement" check >/proofmesh-out/check.log 2>&1; then
    cat /proofmesh-out/check.log
    exit 1
fi
grep -q '^MODULES ' /proofmesh-out/check.log
dependencies=$(sed -n 's/^MODULES //p' /proofmesh-out/check.log)
set --
for dependency in $dependencies; do
    test "$dependency" != "$module" || continue
    case "$dependency" in ''|*[!A-Za-z0-9_.]*) exit 1;; esac
    dep_path="/proofmesh-out/$dependency.kproof"
    "$checker" --export-kproof "$dependency" "$dep_path"
    printf '%s\\n' "$dependency"
    set -- "$@" "$dep_path"
done >/proofmesh-out/dependencies
leaf=/proofmesh-out/leaf.kproof
"$checker" --export-kproof "$module" "$leaf"
"$checker" --check-kproof "$module" "$statement" check "$leaf" "$@"
"""


def _read_artifact(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError("missing or invalid KProof file")
    with path.open("rb") as stream:
        data = stream.read(MAX_KPROOF_BYTES + 1)
    if len(data) > MAX_KPROOF_BYTES or not data.startswith(KPROOF_MAGIC) or len(data) <= len(KPROOF_MAGIC):
        raise ValueError("invalid or oversized KProof file")
    return data


def _dependency_digest(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError("missing KProof dependency")
    with path.open("rb") as stream:
        if stream.read(len(KPROOF_MAGIC)) != KPROOF_MAGIC:
            raise ValueError("invalid KProof dependency")
        stream.seek(0)
        return hashlib.file_digest(stream, "sha256").hexdigest()


def certificate(verifier, source, module, statement, allowed_imports, *, overlays=()):
    if not isinstance(module, str) or not CERT_MODULE.fullmatch(module):
        raise ValueError("invalid Goldbach proof module")
    guard = check_lean_source(source, allowed_imports=set(allowed_imports), target_module=module, forbid_global_simp=True)
    if not guard.ok:
        raise ValueError("merged source failed certificate guard: " + ", ".join(guard.errors)[:600])
    with tempfile.TemporaryDirectory(prefix="proofmesh-kproof-") as temporary:
        inputs, outputs = (Path(temporary).resolve() / name for name in ("input", "output"))
        inputs.mkdir(mode=0o755)
        inputs.chmod(0o755)
        outputs.mkdir()
        outputs.chmod(0o777)
        for name, value in (("source.lean", source), ("statement.txt", statement)):
            path = inputs / name
            path.write_bytes(value.encode("utf-8"))
            path.chmod(0o644)
        mounts = [(path, f"/tmp/proofmesh-overlay-{i}") for i, path in enumerate(overlays)]
        run_container(verifier.l1_image, ["lake", "env", "sh", "-c", _CERTIFICATE, "proofmesh-certificate", module,
                                  module.replace(".", "/"), ":".join(guest for _, guest in mounts),
                                  f"--threads={verifier.l1_cpus}", *LEAN_OPTIONS],
                timeout=verifier.l2_timeout, memory=verifier.l1_memory_limit, cpus=verifier.l1_cpus,
                mounts=((inputs, "/proofmesh-in", True), (outputs, "/proofmesh-out", False)), overlays=mounts)
        proof = _read_artifact(outputs / "leaf.kproof")
        listing = outputs / "dependencies"
        if listing.is_symlink() or not listing.is_file() or listing.stat().st_size > 128 * 1024:
            raise ValueError("invalid KProof dependency list")
        dependencies = []
        for name in listing.read_text(encoding="utf-8").splitlines():
            if not DEPENDENCY.fullmatch(name):
                raise ValueError("invalid KProof dependency name")
            dependencies.append(dict(module=name, sha256=_dependency_digest(outputs / (name + ".kproof"))))
    return dict(source_sha256=digest(source.encode("utf-8")), kproof_sha256=digest(proof),
                kproof=base64.b64encode(proof).decode("ascii"), dependencies=dependencies)


def probe(verifier, baseline, *, advanced=False):
    if verifier.active_sandbox != "docker":
        raise ValueError("admission requires a Docker sandbox")
    verify_image_baseline(verifier, verifier.l1_image, baseline)
    imports = (("Mathlib",), ("Main", "Statements"), (COMMUNITY_PROBE,))
    passed = compile_probes(verifier, dict(zip(PROBES, imports, strict=True)))
    if advanced:
        module = "Conjectures.Demo.ProofMeshCertificateProbe"
        certificate(verifier, f"import Mathlib\n\ntheorem {module} : True := by trivial\n", module, "True", ["Mathlib"])
        passed["kproof"] = True
    return passed
