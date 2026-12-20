"""Resolve reviewed inputs from this checkout without following remote branch tips."""
import json
import re
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def plan(root):
    pins = json.loads((root / "deploy/production/release.json").read_text())
    if set(pins) != {"client", "web"}:
        raise ValueError("expected client and web revisions")
    for name, sha in pins.items():
        if not re.fullmatch("[0-9a-f]{40}", sha):
            raise ValueError(f"pin {name} to a full commit")
    tag = (root / "deploy/verifier/release-tag").read_text().strip()
    if not re.fullmatch(r"participant-v3\.\d+\.\d+", tag):
        raise ValueError("expected a stable participant v3 tag")
    image = "ghcr.io/proofmesh-org/proofmesh-verifier:" + tag
    compose = (root / "deploy/verifier/compose.yml").read_text()
    if re.findall(r"^ +image: (.+)$", compose, re.M) != [image]:
        raise ValueError("Compose and release-tag disagree")
    return {**pins, "image": image}


def release_version(root):
    version = tomllib.loads((root / "pyproject.toml").read_text())["project"]["version"]
    workspace = tomllib.loads((root / "rust/Cargo.toml").read_text())["workspace"]
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or workspace["package"]["version"] != version:
        raise ValueError("align Python and Rust release versions before merging main")
    for name, key in [("rust/crates/pm-domain/src/lib.rs", "pub const HOST_VERSION: &str")]:
        if not re.search(rf'^{key}\s*=\s*"{re.escape(version)}";?$', (root / name).read_text(), re.M):
            raise ValueError(f"{name} does not advertise {version}")
    return version


if __name__ == "__main__":
    version = release_version(ROOT)
    for field, value in plan(ROOT).items():
        print(f"{field}={value}")
    print(f"version={version}")
