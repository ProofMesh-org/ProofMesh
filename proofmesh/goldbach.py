"""Run the pinned Goldbach compiler and certificate checker in this process.

The Worker already runs inside the verifier image, so certificate export uses the
local project instead of spawning a sibling container.  The export still runs in
the verifier's compile domain (sandbox, compile lock, slots, ``-M``/``-j``): see
:meth:`proofmesh.verifier.Verifier.certificate_export`.
"""

import base64
import hashlib
import os
import tempfile
from pathlib import Path

from .admission import digest
from .goldbach_contract import DEPENDENCY, KPROOF_MAGIC, MAX_KPROOF_BYTES, MODULE as CERT_MODULE
from .guard import check_lean_source
from .verifier import admission_probe, compile_probes, verify_toolchain_baseline

COMMUNITY_PROBE = "Conjectures.Demo.ProofMeshBaseline"
# The Host policy now supplies the probe import sets; the Goldbach in-place
# probe keeps its own default table so a Goldbach deployment can still prove
# the same three imports (Mathlib, the project, the community module).
PROBES = ("mathlib", "grh", "community")
PROBE_IMPORTS = (("Mathlib",), ("Main", "Statements"), (COMMUNITY_PROBE,))


_CERTIFICATE = """
set -eu
umask 022
module=$1
relative=$2
overlays=$3
inputs=$4
outputs=$5
build=$6
shift 6
if [ -n "$overlays" ]; then export LEAN_PATH="$overlays${LEAN_PATH:+:$LEAN_PATH}"; fi
mkdir -p "$build/$(dirname "$relative")"
cp "$inputs/source.lean" "$build/$relative.lean"
lean "$@" -R "$build" -o "$build/$relative.olean" "$build/$relative.lean"
export LEAN_PATH="$build${LEAN_PATH:+:$LEAN_PATH}"
checker=.lake/build/bin/checklemma
statement=$inputs/statement.txt
if ! "$checker" "$module" "$statement" check >"$outputs/check.log" 2>&1; then
    cat "$outputs/check.log"
    exit 1
fi
grep -q '^MODULES ' "$outputs/check.log"
dependencies=$(sed -n 's/^MODULES //p' "$outputs/check.log")
set --
for dependency in $dependencies; do
    test "$dependency" != "$module" || continue
    case "$dependency" in ''|*[!A-Za-z0-9_.]*) exit 1;; esac
    dep_path="$outputs/$dependency.kproof"
    "$checker" --export-kproof "$dependency" "$dep_path"
    printf '%s\\n' "$dependency"
    set -- "$@" "$dep_path"
done >"$outputs/dependencies"
leaf=$outputs/leaf.kproof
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
    guard = check_lean_source(source, allowed_imports=set(allowed_imports), target_module=module,
                              forbid_global_simp=True, single_file=True)
    if not guard.ok:
        raise ValueError("merged source failed certificate guard: " + ", ".join(guard.errors)[:600])
    with tempfile.TemporaryDirectory(prefix="proofmesh-kproof-") as temporary:
        root = Path(temporary).resolve()
        inputs, outputs, build = (root / name for name in ("input", "output", "build"))
        for directory in (inputs, outputs, build):
            directory.mkdir()
        for name, value in (("source.lean", source), ("statement.txt", statement)):
            (inputs / name).write_bytes(value.encode("utf-8"))
        overlay_paths = tuple(Path(path).resolve() for path in overlays)
        search = os.pathsep.join(map(str, overlay_paths))
        # The export payload is the shell script argument vector. The verifier
        # appends the shared ``--threads``/``-M``/``-j`` budget and runs it in the
        # same sandbox and slot domain as an L1/L2 compile.
        payload = ["sh", "-c", _CERTIFICATE, "proofmesh-certificate", module,
                   module.replace(".", "/"), search, str(inputs), str(outputs), str(build)]
        with tempfile.TemporaryFile() as log:
            code = verifier.certificate_export(payload, root=root, log=log, timeout=verifier.l2_timeout,
                                               overlays=overlay_paths)
            if code:
                log.seek(0)
                raise ValueError("certificate export failed: "
                                 + log.read(2048).decode("utf-8", errors="replace").strip())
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
    with admission_probe("baseline"):
        verify_toolchain_baseline(verifier, baseline)
    passed = compile_probes(verifier, dict(zip(PROBES, PROBE_IMPORTS, strict=True)))
    if advanced:
        module = "Conjectures.Demo.ProofMeshCertificateProbe"
        with admission_probe("certificate export"):
            certificate(verifier, f"import Mathlib\n\ntheorem {module} : True := by trivial\n", module, "True",
                        ["Mathlib"])
        passed["kproof"] = True
    return passed
