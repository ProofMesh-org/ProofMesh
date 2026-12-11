"""Statically check deploy/Dockerfile.verifier against the verifier image contract.

Only the Dockerfile text is read: no Docker daemon, no registry, no container.
That keeps the check usable in the fast lint job and on machines without Docker,
while still catching the regressions that matter for issue #274:

* the image must not run as root (uid 1000 build user);
* the image must carry the OCI revision label;
* no Docker socket may be required or mounted;
* the Lean release asset must be checksum-verified;
* the ``LEAN_VERSION`` / ``LEAN_SHA256`` / ``LEAN_ARM64_SHA256`` build args must
  keep their names and non-empty defaults, because the toolchain single-source
  test (REF-1) pins them from ``proofmesh/toolchain.py``;
* the ``heavy`` tier must only be produced from audited artefacts supplied as a
  named build context.

Run ``python scripts/check_verifier_image.py`` (add ``--json`` in CI).
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[1]
DEFAULT = ROOT / "deploy" / "Dockerfile.verifier"

STAGE = re.compile(r"^FROM\s+\S+\s+AS\s+([A-Za-z0-9_.-]+)$", re.IGNORECASE)
ARG = re.compile(r"^ARG\s+([A-Za-z_][A-Za-z0-9_]*)(?:=(.*))?$")
USER = re.compile(r"^USER\s+(\S+)$", re.IGNORECASE)
COPY_FROM = re.compile(r"^COPY\s+--from=([A-Za-z0-9_.-]+)", re.IGNORECASE)
USERADD = re.compile(r"^RUN\s+useradd\b[^\n]*?-u\s+1000\s+([A-Za-z_][A-Za-z0-9_.-]*)")


class Check:
    def __init__(self, name, ok, detail):
        self.name = name
        self.ok = ok
        self.detail = detail


def instructions(text):
    """Dockerfile reads as logical instructions; continuations must be joined.

    The project build ``RUN`` spans several ``\\``-continued lines, so a naive
    line scan misses both the ``USER``/``RUN`` ordering and the ``lake build``
    anchor.
    """
    joined, buffer = [], []
    for raw in text.splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.endswith("\\"):
            buffer.append(stripped[:-1].strip())
            continue
        buffer.append(stripped)
        joined.append(" ".join(buffer))
        buffer = []
    if buffer:
        joined.append(" ".join(buffer))
    return joined


def _parse(text):
    stages, args, users, copies, runs = [], {}, [], [], []
    for line in instructions(text):
        stage = STAGE.match(line)
        if stage:
            stages.append(stage[1])
            continue
        arg = ARG.match(line)
        if arg:
            args.setdefault(arg[1], []).append(arg[2])
            continue
        user = USER.match(line)
        if user:
            users.append(user[1])
            continue
        copy = COPY_FROM.match(line)
        if copy:
            copies.append(copy[1])
            continue
        if line.upper().startswith("RUN "):
            runs.append(line)
    return stages, args, users, copies, runs


def check(text):
    stages, args, users, copies, runs = _parse(text)
    results = []

    results.append(Check(
        "stages basic/heavy/verifier",
        all(stage in stages for stage in ("basic", "heavy", "verifier")),
        "found: " + ", ".join(stages)))

    useradd = next((USERADD.match(run) for run in runs if USERADD.match(run)), None)
    account = useradd[1] if useradd else None
    results.append(Check(
        "non-root build user (uid 1000)",
        bool(account) and account in users,
        f"useradd -u 1000 {account}, USER {account}" if account and account in users
        else (f"useradd -u 1000 {account} but no matching USER" if account else "no 'useradd ... -u 1000' line")))

    build_user = [index for index, user in enumerate(instructions(text))
                  if USER.match(user) and user.split()[1] == account]
    lake_runs = [index for index, line in enumerate(instructions(text))
                 if line.upper().startswith("RUN ") and "lake build" in line]
    results.append(Check(
        "USER before the project build",
        bool(build_user) and bool(lake_runs) and min(build_user) < min(lake_runs),
        f"USER at instruction {min(build_user) if build_user else None}, "
        f"first lake build RUN at {min(lake_runs) if lake_runs else None}"))

    results.append(Check(
        "OCI revision label",
        "org.opencontainers.image.revision" in text,
        "LABEL org.opencontainers.image.revision present"
        if "org.opencontainers.image.revision" in text else "missing label"))

    results.append(Check(
        "no Docker socket",
        "docker.sock" not in text,
        "no docker.sock reference" if "docker.sock" not in text else "Dockerfile references docker.sock"))

    results.append(Check(
        "Lean asset checksum verification",
        "sha256sum -c" in text,
        "sha256sum -c present" if "sha256sum -c" in text else "no sha256sum -c step"))

    pinned = {}
    for name in ("LEAN_VERSION", "LEAN_SHA256", "LEAN_ARM64_SHA256"):
        values = args.get(name, [])
        default = values[0] if values else None
        pinned[name] = bool(values) and bool(default and default.strip())
    results.append(Check(
        "Lean build args keep names and defaults",
        all(pinned.values()),
        ", ".join(f"{name}={'set' if ok else 'missing/empty'}" for name, ok in pinned.items())))

    toolchain_guard = "lean-toolchain" in text and "leanprover/lean4:v${LEAN_VERSION}" in text
    results.append(Check(
        "build asserts lean-toolchain matches LEAN_VERSION",
        toolchain_guard,
        "lean-toolchain compared with leanprover/lean4:v${LEAN_VERSION}"
        if toolchain_guard else "no lean-toolchain equality check"))

    has_heavy_copy = "prewarmed" in copies
    results.append(Check(
        "heavy tier consumes the audited prewarmed context",
        has_heavy_copy,
        "COPY --from=prewarmed present" if has_heavy_copy else "heavy stage does not copy a prewarmed context"))

    entrypoint = 'ENTRYPOINT ["python3", "-I", "/opt/proofmesh/worker.pyz"]'
    results.append(Check(
        "unprivileged Worker entrypoint",
        entrypoint in text and "COPY --from=worker_bundle worker.pyz /opt/proofmesh/worker.pyz" in text
        and "chmod 0755 /opt/proofmesh && chmod 0444 /opt/proofmesh/worker.pyz" in text
        and "python3 -I /opt/proofmesh/worker.pyz --version" in text,
        "both image tiers inherit the readable Worker bundle and check it during build"))
    return results


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dockerfile", nargs="?", type=Path, default=DEFAULT)
    parser.add_argument("--json", action="store_true", help="machine-readable output")
    args = parser.parse_args(argv)
    try:
        text = args.dockerfile.read_text(encoding="utf-8")
    except OSError as exc:
        print(f"check-verifier-image: cannot read {args.dockerfile}: {exc}", file=sys.stderr)
        return 2
    results = check(text)
    failed = [item for item in results if not item.ok]
    if args.json:
        print(json.dumps({"dockerfile": str(args.dockerfile), "ok": not failed,
                          "checks": [{"name": item.name, "ok": item.ok, "detail": item.detail}
                                     for item in results]}, ensure_ascii=False, indent=2))
    else:
        width = max(len(item.name) for item in results)
        for item in results:
            print(f"{'PASS' if item.ok else 'FAIL'}  {item.name.ljust(width)}  {item.detail}")
        print()
        print(f"{len(results) - len(failed)}/{len(results)} checks passed")
    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
