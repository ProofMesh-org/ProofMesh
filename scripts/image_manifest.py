"""Emit the verifier image hand-off documents from build outputs.

The image owner publishes three artefacts that other parts of the cluster consume:

* ``runtime.json`` — read by ``scripts/build_worker.py --runtime-json`` to inject
  ``--backend lean --l1-sandbox docker --l1-image ... --l2-image ...`` into the
  Worker bundle, and embedded verbatim as ``runtime`` in ``worker-bundle.json``.
* ``admission-policy.json`` — loaded by ``proofmesh.admission.AdmissionPolicy``.
  ``--worker-binding`` adds the ``worker_bindings`` the Host needs to authorize a
  Worker above ``profile="basic"``; without it a heavy image is published but never
  authorized (``authorized_environment()`` degrades to basic with no modules).
* ``summary.md`` — the Markdown block appended to ``$GITHUB_STEP_SUMMARY``.

Everything is deterministic: keys are sorted, no timestamps are written, and the
``baseline_id`` is computed with the same fingerprint the Host uses, so the same
inputs always produce byte-identical files.

Only the standard library is imported: the script runs in CI jobs that install
nothing, and it must not drag in ``psycopg`` through ``proofmesh``.
"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

# Mirrored from proofmesh/admission.py. Kept as a copy on purpose: this script must
# stay importable without the runtime dependencies, and a test asserts that the
# policy it emits still loads through the real AdmissionPolicy.
SHA256 = re.compile(r"[a-f0-9]{64}")
COMMIT = re.compile(r"[a-f0-9]{40}")
IMAGE = re.compile(r"[a-z0-9][a-z0-9./:_-]{0,254}@sha256:[a-f0-9]{64}")
TOOLCHAIN = re.compile(r"leanprover/lean4:v[0-9]+\.[0-9]+\.[0-9]+(?:-rc[0-9]+)?")
WORKER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,79}")
MEMBER = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,31}")
PROBE_MODULE = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*")
MODULE_BUILD = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*@[a-f0-9]{64}")
ARCHES = ("amd64", "arm64")
PROFILES = ("basic", "heavy")
SESSION_SECONDS = (60, 86400)


class Error(ValueError):
    """Invalid input; printed as a one-line diagnostic with a non-zero exit."""


def _match(value, pattern, label):
    if not isinstance(value, str) or not pattern.fullmatch(value):
        raise Error(f"invalid {label}: {value!r}")
    return value


def _sha256_arg(value, label):
    return _match(value, SHA256, label)


def _image_arg(value, label):
    return _match(value, IMAGE, label)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def baseline_id(baseline, probes):
    """Same fingerprint as ``AdmissionPolicy``.

    A Goldbach policy has no ``probes`` key at all, and the Host hashes the
    baseline alone in that case; wrapping it would produce an id the Host
    rejects with "image profile baseline_id does not match policy baseline".
    """
    payload = baseline if probes is None else {"baseline": baseline, "probes": probes}
    return digest(json.dumps(payload, sort_keys=True, separators=(",", ":")).encode())


def parse_probes(specs):
    probes = {}
    for spec in specs or ():
        name, sep, imports = spec.partition("=")
        if not sep:
            raise Error(f"probe must look like name=Import[,Import]: {spec!r}")
        if name == "kproof" or not WORKER.fullmatch(name):
            raise Error(f"invalid probe name: {name!r}")
        if name in probes:
            raise Error(f"duplicate probe name: {name!r}")
        modules = [item.strip() for item in imports.split(",")]
        if not modules or any(not item for item in modules):
            raise Error(f"probe {name!r} needs at least one import")
        for module in modules:
            _match(module, PROBE_MODULE, f"probe import of {name}")
        probes[name] = modules
    return probes


def parse_digests(specs):
    digests = {}
    for spec in specs or ():
        arch, sep, value = spec.partition("=")
        if not sep:
            raise Error(f"digest must look like ARCH=sha256:<hex>: {spec!r}")
        if arch not in ARCHES:
            raise Error(f"unsupported arch: {arch!r} (expected one of {', '.join(ARCHES)})")
        if arch in digests:
            raise Error(f"duplicate digest for arch {arch}")
        digests[arch] = "sha256:" + _sha256_arg(value.removeprefix("sha256:"), f"{arch} digest")
    return digests


def parse_profiles(specs, images):
    profiles = {}
    for spec in specs or ():
        image, sep, profile = spec.partition("=")
        if not sep:
            raise Error(f"image profile must look like IMAGE=basic|heavy: {spec!r}")
        image = _image_arg(image, "image profile target")
        if image not in images:
            raise Error(f"image profile target is not one of the approved images: {image}")
        if profile not in PROFILES:
            raise Error(f"image profile must be one of {', '.join(PROFILES)}: {profile!r}")
        if image in profiles:
            raise Error(f"duplicate image profile for {image}")
        profiles[image] = profile
    return profiles


def parse_worker_bindings(specs, images):
    """Parse ``WORKER_ID=MEMBER_ID@IMAGE[|L2_IMAGE]`` entries.

    ``@`` separates the member from the image because an image reference itself
    contains ``@`` only once (``name@sha256:...``), while a member id cannot
    contain ``@`` at all; ``|`` introduces the optional ``l2_image`` override.
    The result has exactly the shape ``AdmissionPolicy`` validates: without a
    binding the Host degrades every Worker to ``profile="basic", modules=[]``.
    """
    bindings = {}
    for spec in specs or ():
        worker, sep, rest = spec.partition("=")
        if not sep:
            raise Error(f"worker binding must look like WORKER_ID=MEMBER_ID@IMAGE: {spec!r}")
        worker = _match(worker, WORKER, "worker id")
        member, sep, target = rest.partition("@")
        if not sep:
            raise Error(f"worker binding must look like WORKER_ID=MEMBER_ID@IMAGE: {spec!r}")
        member = _match(member, MEMBER, f"member id of {worker}")
        image_spec, _, l2_spec = target.partition("|")
        image = _image_arg(image_spec, f"binding image of {worker}")
        if image not in images:
            raise Error(f"binding image of {worker} is not one of the approved images: {image}")
        binding = {"member_id": member, "image": image}
        if l2_spec:
            l2_image = _image_arg(l2_spec, f"binding l2 image of {worker}")
            if l2_image not in images:
                raise Error(f"binding l2 image of {worker} is not one of the approved images: {l2_image}")
            binding["l2_image"] = l2_image
        if worker in bindings:
            raise Error(f"duplicate worker binding for {worker}")
        bindings[worker] = binding
    return bindings


def parse_modules(specs):
    modules = []
    for spec in specs or ():
        modules.append(_match(spec, MODULE_BUILD, "prewarmed module (MODULE@sha256)"))
    return sorted(modules)


def build(args):
    """Validate every input, then return the three documents."""
    toolchain = _match(args.lean_toolchain, TOOLCHAIN, "lean toolchain")
    lake_manifest = _sha256_arg(args.lake_manifest_sha256, "lake-manifest.json sha256")
    dockerfile = None
    if args.dockerfile_sha256:
        dockerfile = _sha256_arg(args.dockerfile_sha256, "Dockerfile sha256")
    if args.baseline_kind == "project":
        baseline = {
            "project_revision": _match(args.project_revision, COMMIT, "project revision"),
            "lean_toolchain": toolchain,
            "lake_manifest_sha256": lake_manifest,
        }
        if not args.probe:
            raise Error("project baselines need at least one --probe name=Import[,Import]")
        probes = parse_probes(args.probe)
    else:
        if args.probe:
            raise Error("goldbach baselines must not declare probes")
        probes = None
        baseline = {
            "goldbach_commit": _match(args.goldbach_commit, COMMIT, "goldbach commit"),
            "lean_toolchain": toolchain,
            "lake_manifest_sha256": lake_manifest,
        }

    images = [_image_arg(args.l1, "l1 image")]
    for label, value in (("l2", args.l2), ("modules", args.modules)):
        if value is None:
            continue
        images.append(_image_arg(value, f"{label} image"))
    if args.l2 is not None and args.l1 is None:  # unreachable, kept explicit
        raise Error("l2 requires l1")
    approved = list(dict.fromkeys(images))

    profiles = parse_profiles(args.image_profile, images)
    bindings = parse_worker_bindings(args.worker_binding, images)
    modules = parse_modules(args.prewarmed)
    if modules and "heavy" not in profiles.values():
        raise Error("--prewarmed requires at least one image profiled as heavy")

    bounds = SESSION_SECONDS
    if not bounds[0] <= args.session_seconds <= bounds[1]:
        raise Error(f"session_seconds must be between {bounds[0]} and {bounds[1]}")

    record = baseline_id(baseline, probes)
    runtime = {
        "backend": "docker",
        "baseline_id": record,
        "images": {key: value for key, value in
                   (("l1", args.l1), ("l2", args.l2), ("modules", args.modules)) if value is not None},
        "lean_toolchain": toolchain,
    }
    policy = {"baseline": baseline, "images": approved, "session_seconds": args.session_seconds}
    if probes is not None:
        policy["probes"] = probes
    if profiles:
        policy["image_profiles_version"] = 1
        policy["image_profiles"] = {
            image: {
                "profile": profiles.get(image, "basic"),
                "prewarmed_modules": modules if profiles.get(image) == "heavy" else [],
                "baseline_id": record,
            }
            for image in approved
        }
    if bindings:
        policy["worker_bindings"] = bindings

    summary = ["## Verifier image hand-off", ""]
    summary.extend([
        "| field | value |",
        "| :--- | :--- |",
        f"| baseline kind | `{args.baseline_kind}` |",
        f"| baseline_id | `{record}` |",
        f"| lean toolchain | `{toolchain}` |",
    ])
    if args.baseline_kind == "project":
        summary.append(f"| project revision | `{baseline['project_revision']}` |")
    else:
        summary.append(f"| goldbach commit | `{baseline['goldbach_commit']}` |")
    summary.append(f"| lake manifest sha256 | `{lake_manifest}` |")
    if dockerfile:
        summary.append(f"| dockerfile sha256 | `{dockerfile}` |")
    if probes:
        rendered = ", ".join(f"`{name}`=[{', '.join(modules)}]" for name, modules in sorted(probes.items()))
        summary.append(f"| probes | {rendered} |")
    summary.extend(["", "| role | image | profile |", "| :--- | :--- | :--- |"])
    for role, image in (("l1", args.l1), ("l2", args.l2), ("modules", args.modules)):
        if image is None:
            continue
        summary.append(f"| {role} | `{image}` | {profiles.get(image, '—')} |")
    digests = parse_digests(args.digest)
    if digests:
        summary.extend(["", "| arch | digest |", "| :--- | :--- |"])
        for arch in ARCHES:
            if arch in digests:
                summary.append(f"| {arch} | `{digests[arch]}` |")
    if bindings:
        summary.extend(["", "| worker | member | image | l2 image |", "| :--- | :--- | :--- | :--- |"])
        for worker in sorted(bindings):
            binding = bindings[worker]
            l2_image = binding.get("l2_image", "—")
            summary.append(f"| `{worker}` | `{binding['member_id']}` | `{binding['image']}` | `{l2_image}` |")
    elif "heavy" in profiles.values():
        summary.extend([
            "",
            "> **未提供 `--worker-binding`：heavy 授权会退化为 basic。**",
            "> `AdmissionPolicy.authorized_environment()` 在没有绑定记录时固定返回",
            '> `profile="basic", modules=[]`，即使策略声明了 heavy 档与预热模块。',
            "> Host 管理员必须在策略里为每个受信 Worker 补 `worker_bindings`，否则",
            "> 预热模块与 heavy 档不会被授权。",
        ])
    summary.append("")
    return runtime, policy, "\n".join(summary), digests


def _dump(document):
    return json.dumps(document, indent=2, ensure_ascii=False, sort_keys=True) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", type=Path, required=True,
                        help="directory for runtime.json, admission-policy.json and summary.md")
    parser.add_argument("--lean-toolchain", required=True,
                        help="lean-toolchain file content, e.g. leanprover/lean4:v4.36.0")
    parser.add_argument("--lake-manifest-sha256", required=True,
                        help="sha256 of the build context's lake-manifest.json")
    parser.add_argument("--dockerfile-sha256",
                        help="sha256 of the build definition (deploy/Dockerfile.verifier); "
                             "recorded in the summary so a hand-off can be traced to one image recipe")
    parser.add_argument("--baseline-kind", choices=("project", "goldbach"), default="project")
    parser.add_argument("--project-revision", help="40-hex commit of the Lean project checkout")
    parser.add_argument("--goldbach-commit", help="40-hex commit of the Goldbach checkout")
    parser.add_argument("--l1", required=True, help="immutable l1 image reference (name@sha256:...)")
    parser.add_argument("--l2", help="immutable l2 image reference")
    parser.add_argument("--modules", help="immutable modules image reference")
    parser.add_argument("--probe", action="append", metavar="NAME=IMPORT[,IMPORT]",
                        help="compile probe; required for project baselines, repeatable")
    parser.add_argument("--image-profile", action="append", metavar="IMAGE=basic|heavy",
                        help="declare a published image tier, repeatable")
    parser.add_argument("--prewarmed", action="append", metavar="MODULE@sha256",
                        help="module baked into the heavy image, repeatable")
    parser.add_argument("--worker-binding", action="append",
                        metavar="WORKER_ID=MEMBER_ID@IMAGE[|L2_IMAGE]",
                        help="authorize one Worker for an approved image; without it the "
                             "Host degrades every Worker to profile=basic, modules=[], repeatable")
    parser.add_argument("--session-seconds", type=int, default=3600)
    parser.add_argument("--digest", action="append", metavar="ARCH=sha256:HEX",
                        help="optional per-arch digest for the summary, repeatable")
    args = parser.parse_args(argv)
    if args.baseline_kind == "project" and not args.project_revision:
        parser.error("--project-revision is required for project baselines")
    if args.baseline_kind == "goldbach" and args.goldbach_commit is None:
        parser.error("--goldbach-commit is required for goldbach baselines")
    try:
        runtime, policy, summary, digests = build(args)
    except Error as exc:
        print(f"image-manifest: {exc}", file=sys.stderr)
        return 2

    args.out_dir.mkdir(parents=True, exist_ok=True)
    (args.out_dir / "runtime.json").write_text(_dump(runtime), encoding="utf-8")
    (args.out_dir / "admission-policy.json").write_text(_dump(policy), encoding="utf-8")
    (args.out_dir / "summary.md").write_text(summary, encoding="utf-8")
    print(json.dumps({"runtime": str(args.out_dir / "runtime.json"),
                      "policy": str(args.out_dir / "admission-policy.json"),
                      "summary": str(args.out_dir / "summary.md"),
                      "baseline_id": runtime["baseline_id"],
                      "digests": digests}, ensure_ascii=False, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
