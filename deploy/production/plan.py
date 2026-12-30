"""Resolve reviewed inputs from this checkout without following remote branch tips."""
import json
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ALLOWED_GOLDBACH_REPOS = (
    "ProofMesh-org/goldbach-proofs",
    "CGandGameEngineLearner/goldbach-proofs",
)
EXPECTED_RELEASE_KEYS = {
    "schema_version",
    "client",
    "web",
    "verifier",
    "goldbach_baseline",
}


def dev_client_pin(root):
    """The unprivileged DEV bundle checkout is independent of the stable BOM."""
    workflow = (root / ".github/workflows/participant-v3.yml").read_text(encoding="utf-8")
    match = re.search(
        r"repository:\s*ProofMesh-org/proofmesh-client\b[^\n]*\n"
        r"(?:[ \t]*#[^\n]*\n)*[ \t]*ref:[ \t]*([0-9a-f]{40})[ \t]*\n[ \t]*path:[ \t]*client[ \t]*(?:\n|$)",
        workflow,
    )
    if match is None:
        raise ValueError("participant-v3.yml must pin DEV Client to a literal 40-char commit")
    return match.group(1)


def check_bom(root):
    pins = json.loads((root / "deploy/production/release.json").read_text(encoding="utf-8"))
    if set(pins) != EXPECTED_RELEASE_KEYS or pins.get("schema_version") != 2:
        raise ValueError("release.json must have schema_version=2 and client/web/verifier/goldbach_baseline")
    for name in ("client", "web", "verifier"):
        if not re.fullmatch("[0-9a-f]{40}", str(pins.get(name, ""))):
            raise ValueError(f"pin {name} to a 40-char commit")
    gb = pins.get("goldbach_baseline")
    if (
        not isinstance(gb, dict)
        or gb.get("repo") not in ALLOWED_GOLDBACH_REPOS
        or not re.fullmatch("[0-9a-f]{40}", str(gb.get("commit", "")))
        or not re.fullmatch("[0-9a-f]{64}", str(gb.get("lake_manifest_sha256", "")))
        or not str(gb.get("lean_toolchain", "")).startswith("leanprover/lean4:v")
    ):
        raise ValueError("invalid goldbach_baseline pin")
    wb = json.loads((root / "tests/cross_repo/workbenches-v1.json").read_text(encoding="utf-8"))
    for key in ("bench_725", "bench_lean4", "verifier"):
        commit = str((wb.get(key) or {}).get("commit", ""))
        if not re.fullmatch("[0-9a-f]{40}", commit):
            raise ValueError(f"workbenches-v1.json {key}.commit must be a 40-char commit")
    if wb["verifier"]["commit"] != pins["verifier"]:
        raise ValueError("workbenches-v1.json verifier.commit != release.json verifier")
    dev_client_pin(root)
    workflow = (root / ".github/workflows/participant-v3.yml").read_text(encoding="utf-8")
    if not re.search(
        r"repository:\s*ProofMesh-org/proofmesh-client\s+path:\s*stable-client\s+"
        rf"ref:\s*{pins['client']}\s*$",
        workflow, re.M,
    ):
        raise ValueError("participant-v3.yml stable client ref != release.json client")
    pimg = (root / ".github/workflows/participant-image.yml").read_text(encoding="utf-8")
    if "refs/heads/main" in pimg and "goldbach-proofs" in pimg:
        raise ValueError("participant-image.yml must not fetch floating goldbach-proofs refs/heads/main")
    if any(
        ":participant-v1" in line
        for line in pimg.splitlines()
        if not line.lstrip().startswith("#")
    ):
        raise ValueError("participant-image.yml must not reference retired :participant-v1 alias (DEC-29)")
    orphan_shas = ("7a5f0137", "35a56586", "ff7e0eb2", "595b83ec", "120c92f0")
    for rel_path in (
        "deploy/production/release.json",
        "tests/cross_repo/workbenches-v1.json",
        ".github/workflows/participant-v3.yml",
        ".github/workflows/participant-image.yml",
        ".github/workflows/workbench-cross-repo.yml",
    ):
        raw_text = (root / rel_path).read_text(encoding="utf-8")
        for orphan in orphan_shas:
            if orphan in raw_text:
                raise ValueError(f"{rel_path} references orphan commit prefix {orphan}")
    wcr = (root / ".github/workflows/workbench-cross-repo.yml").read_text(encoding="utf-8")
    if (
        re.search(
            r"repository:\s*ProofMesh-org/ProofMesh-Verifier\b[\s\S]{0,300}?\bref:\s*[0-9a-f]{40}\b",
            wcr,
        )
        or re.search(
            r"\bref:\s*[0-9a-f]{40}\b[\s\S]{0,300}?repository:\s*ProofMesh-org/ProofMesh-Verifier\b",
            wcr,
        )
        or re.search(
            r"ProofMesh-org/ProofMesh-Verifier(?:\.git)?\b[^\n]{0,120}\b[0-9a-f]{40}\b",
            wcr,
        )
    ):
        raise ValueError("workbench-cross-repo.yml must resolve ProofMesh-Verifier from workbenches-v1.json")
    return pins


def plan(root):
    pins = check_bom(root)
    tag = (root / "deploy/verifier/release-tag").read_text(encoding="utf-8").strip()
    if not re.fullmatch(r"participant-v3\.\d+\.\d+", tag):
        raise ValueError("expected a stable participant v3 tag")
    image = "ghcr.io/proofmesh-org/proofmesh-verifier:" + tag
    compose = (root / "deploy/verifier/compose.yml").read_text(encoding="utf-8")
    if re.findall(r"^ +image: (.+)$", compose, re.M) != [image]:
        raise ValueError("Compose and release-tag disagree")
    return {
        "client": pins["client"],
        "web": pins["web"],
        "verifier": pins["verifier"],
        "image": image,
    }


def release_version(root):
    version = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))["project"]["version"]
    workspace = tomllib.loads((root / "rust/Cargo.toml").read_text(encoding="utf-8"))["workspace"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or workspace["package"]["version"] != version:
        raise ValueError("align Python and Rust release versions before merging main")
    for name, key in [("rust/crates/pm-domain/src/lib.rs", "pub const HOST_VERSION: &str")]:
        if not re.search(rf'^{key}\s*=\s*"{re.escape(version)}";?$', (root / name).read_text(encoding="utf-8"), re.M):
            raise ValueError(f"{name} does not advertise {version}")
    return version


if __name__ == "__main__":
    version = release_version(ROOT)
    resolved = plan(ROOT)
    if "--dev-client" in sys.argv[1:]:
        print(dev_client_pin(ROOT))
    elif "--check-bom" in sys.argv[1:]:
        print("BOM OK")
    else:
        for field, value in resolved.items():
            print(f"{field}={value}")
        print(f"version={version}")
