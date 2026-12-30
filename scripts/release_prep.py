#!/usr/bin/env python3
"""Prepare a ProofMesh release by atomically syncing all version, lock, and BOM pins.

Synchronizes the full set of files validated by ``deploy/production/plan.py`` and
``.github/workflows/bom-drift.yml``:
  1. pyproject.toml ([project].version)
  2. rust/Cargo.toml ([workspace.package].version)
  3. rust/Cargo.lock (all workspace member [[package]] blocks)
  4. rust/crates/pm-domain/src/lib.rs (HOST_VERSION, optional RECOMMENDED_CLIENT_VERSION)
  5. deploy/production/release.json (client, web, verifier)
  6. tests/cross_repo/workbenches-v1.json (verifier.commit)
  7. .github/workflows/participant-v3.yml (stable Client checkout only)
  8. deploy/verifier/release-tag (when --participant-tag is given)
  9. deploy/verifier/compose.yml (when --participant-tag is given)
 10. scripts/check_image_pull.py (DEFAULT_IMAGE, when --participant-tag is given)

The DEV Client checkout in participant-v3.yml is validated but never rewritten by production release prep.

Stdlib-only (Python 3.11+). Supports ``--dry-run`` validation against ``plan.py``
before writing any files.
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import re
import subprocess
import sys
import tempfile
import time
import tomllib
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Callable

ROOT = Path(__file__).resolve().parents[1]

SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
SHA40_RE = re.compile(r"^[0-9a-f]{40}$")
PARTICIPANT_TAG_RE = re.compile(r"^participant-v3\.\d+\.\d+$")

COMPONENT_REPOS: dict[str, str] = {
    "client": "ProofMesh-org/proofmesh-client",
    "web": "ProofMesh-org/proofmesh-web",
    "verifier": "ProofMesh-org/ProofMesh-Verifier",
}

READONLY_PLAN_FILES = (
    ".github/workflows/participant-image.yml",
    ".github/workflows/workbench-cross-repo.yml",
)

MANAGED_FILES = (
    "pyproject.toml",
    "rust/Cargo.toml",
    "rust/Cargo.lock",
    "rust/crates/pm-domain/src/lib.rs",
    "deploy/production/release.json",
    "tests/cross_repo/workbenches-v1.json",
    ".github/workflows/participant-v3.yml",
    "deploy/verifier/release-tag",
    "deploy/verifier/compose.yml",
    "scripts/check_image_pull.py",
)


@dataclass(frozen=True)
class ReleaseSnapshot:
    version: str
    recommended_client_version: str
    client: str
    web: str
    verifier: str
    participant_tag: str


@dataclass(frozen=True)
class PrepResult:
    dry_run: bool
    previous_version: str
    latest_tag: str | None
    target_version: str
    previous: ReleaseSnapshot
    target: ReleaseSnapshot
    changed_components: list[str]
    updated_files: list[str]
    ancestry_verified: bool
    compose_parity_verified: bool


def parse_semver(value: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(value.strip())
    if not match:
        raise ValueError(f"invalid SemVer '{value}': expected X.Y.Z without leading zeros")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def bump_semver(base: str, kind: str) -> str:
    major, minor, patch = parse_semver(base)
    if kind == "patch":
        return f"{major}.{minor}.{patch + 1}"
    if kind == "minor":
        return f"{major}.{minor + 1}.0"
    if kind == "major":
        return f"{major + 1}.0.0"
    raise ValueError(f"unsupported bump kind '{kind}': expected patch, minor, or major")


def validate_sha40(name: str, sha: str) -> str:
    cleaned = sha.strip().lower()
    if not SHA40_RE.fullmatch(cleaned):
        raise ValueError(f"{name} must be a 40-char lowercase hex commit SHA, got '{sha}'")
    return cleaned


def validate_participant_tag(tag: str) -> str:
    cleaned = tag.strip()
    if not PARTICIPANT_TAG_RE.fullmatch(cleaned):
        raise ValueError(
            f"participant tag must match 'participant-v3.X.Y', got '{tag}'"
        )
    return cleaned


def _read_with_eol(path: Path) -> tuple[str, str]:
    raw = path.read_bytes()
    eol = "\r\n" if b"\r\n" in raw else "\n"
    text = raw.decode("utf-8").replace("\r\n", "\n")
    return text, eol


def _write_with_eol(path: Path, text: str, eol: str) -> None:
    normalized = text.replace("\r\n", "\n")
    payload = normalized.replace("\n", eol).encode("utf-8")
    path.write_bytes(payload)


def _load_plan_module(root: Path):
    plan_path = root / "deploy/production/plan.py"
    spec = importlib.util.spec_from_file_location("_proofmesh_plan", plan_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {plan_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def discover_workspace_crates(root: Path) -> set[str]:
    cargo_toml = tomllib.loads((root / "rust/Cargo.toml").read_text(encoding="utf-8"))
    members = cargo_toml.get("workspace", {}).get("members", [])
    crates: set[str] = set()
    for member in members:
        member_toml = tomllib.loads(
            (root / "rust" / member / "Cargo.toml").read_text(encoding="utf-8")
        )
        pkg = member_toml.get("package", {})
        version_cfg = pkg.get("version")
        if isinstance(version_cfg, dict) and version_cfg.get("workspace") is True:
            name = pkg.get("name")
            if isinstance(name, str) and name:
                crates.add(name)
    if not crates:
        raise ValueError("no workspace-versioned Rust crates discovered in rust/Cargo.toml")
    return crates


def check_cargo_lock(root: Path, expected_version: str) -> None:
    expected_crates = discover_workspace_crates(root)
    lock_text, _ = _read_with_eol(root / "rust/Cargo.lock")
    seen: dict[str, str] = {}
    for block in lock_text.split("\n[[package]]\n")[1:]:
        if re.search(r"^source\s*=", block, re.M):
            continue
        m_name = re.search(r'^name\s*=\s*"([^"]+)"', block, re.M)
        m_ver = re.search(r'^version\s*=\s*"([^"]+)"', block, re.M)
        if m_name and m_name.group(1) in expected_crates:
            seen[m_name.group(1)] = m_ver.group(1) if m_ver else ""
    missing = sorted(expected_crates - set(seen))
    if missing:
        raise ValueError(f"rust/Cargo.lock is missing workspace crates: {', '.join(missing)}")
    mismatched = {k: v for k, v in sorted(seen.items()) if v != expected_version}
    if mismatched:
        details = ", ".join(f"{k}={v}" for k, v in mismatched.items())
        raise ValueError(
            f"rust/Cargo.lock workspace crate versions do not match {expected_version}: {details}"
        )


def latest_semver_tag(root: Path) -> str | None:
    try:
        out = subprocess.check_output(
            ["git", "tag", "--list", "v*"],
            cwd=root,
            text=True,
            stderr=subprocess.DEVNULL,
        )
    except (FileNotFoundError, subprocess.CalledProcessError):
        return None
    best_tuple: tuple[int, int, int] | None = None
    best_str: str | None = None
    for raw_line in out.splitlines():
        tag = raw_line.strip()
        if not tag.startswith("v"):
            continue
        candidate = tag[1:]
        if not SEMVER_RE.fullmatch(candidate):
            continue
        parsed = parse_semver(candidate)
        if best_tuple is None or parsed > best_tuple:
            best_tuple = parsed
            best_str = candidate
    return best_str


def read_snapshot(root: Path) -> ReleaseSnapshot:
    pyproject = tomllib.loads((root / "pyproject.toml").read_text(encoding="utf-8"))
    version = str(pyproject["project"]["version"])
    lib_rs = (root / "rust/crates/pm-domain/src/lib.rs").read_text(encoding="utf-8")
    m_rec = re.search(
        r'^pub const RECOMMENDED_CLIENT_VERSION: &str\s*=\s*"([^"]+)";$',
        lib_rs,
        re.M,
    )
    recommended = m_rec.group(1) if m_rec else ""
    pins = json.loads((root / "deploy/production/release.json").read_text(encoding="utf-8"))
    tag = (root / "deploy/verifier/release-tag").read_text(encoding="utf-8").strip()
    return ReleaseSnapshot(
        version=version,
        recommended_client_version=recommended,
        client=str(pins["client"]),
        web=str(pins["web"]),
        verifier=str(pins["verifier"]),
        participant_tag=tag,
    )


def _replace_toml_section_version(text: str, section_header: str, new_version: str) -> str:
    lines = text.split("\n")
    in_section = False
    replaced = 0
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_section = stripped == section_header
            continue
        if in_section and re.match(r'^version\s*=\s*"[^"]+"', stripped):
            lines[idx] = re.sub(
                r'^(version\s*=\s*)"[^"]+"',
                rf'\g<1>"{new_version}"',
                line,
                count=1,
            )
            replaced += 1
            break
    if replaced != 1:
        raise ValueError(f"could not uniquely locate version field in {section_header}")
    return "\n".join(lines)


def _update_cargo_lock_text(
    text: str, workspace_crates: set[str], new_version: str
) -> str:
    parts = text.split("\n[[package]]\n")
    header = parts[0]
    updated_crates: set[str] = set()
    rebuilt = [header]
    for block in parts[1:]:
        if not re.search(r"^source\s*=", block, re.M):
            m_name = re.search(r'^name\s*=\s*"([^"]+)"', block, re.M)
            if m_name and m_name.group(1) in workspace_crates:
                new_block, count = re.subn(
                    r'^(version\s*=\s*)"[^"]+"',
                    rf'\g<1>"{new_version}"',
                    block,
                    count=1,
                    flags=re.M,
                )
                if count != 1:
                    raise ValueError(
                        f"failed to update version in rust/Cargo.lock for crate {m_name.group(1)}"
                    )
                block = new_block
                updated_crates.add(m_name.group(1))
        rebuilt.append(block)
    missing = sorted(workspace_crates - updated_crates)
    if missing:
        raise ValueError(
            f"rust/Cargo.lock missing local workspace crates: {', '.join(missing)}"
        )
    return "\n[[package]]\n".join(rebuilt)


def _update_lib_rs_text(
    text: str, new_version: str, recommended_client_version: str | None
) -> str:
    updated, count = re.subn(
        r'^(pub const HOST_VERSION: &str\s*=\s*)"[^"]+";$',
        rf'\g<1>"{new_version}";',
        text,
        flags=re.M,
    )
    if count != 1:
        raise ValueError("could not uniquely update HOST_VERSION in pm-domain/src/lib.rs")
    if recommended_client_version is not None:
        updated, rec_count = re.subn(
            r'^(pub const RECOMMENDED_CLIENT_VERSION: &str\s*=\s*)"[^"]+";$',
            rf'\g<1>"{recommended_client_version}";',
            updated,
            flags=re.M,
        )
        if rec_count != 1:
            raise ValueError(
                "could not uniquely update RECOMMENDED_CLIENT_VERSION in pm-domain/src/lib.rs"
            )
    return updated


def _update_release_json_text(text: str, client: str, web: str, verifier: str) -> str:
    data = json.loads(text)
    data["client"] = client
    data["web"] = web
    data["verifier"] = verifier
    trailing = "\n" if text.endswith("\n") else ""
    return json.dumps(data, indent=2) + trailing


def _update_workbenches_json_text(text: str, verifier: str) -> str:
    data = json.loads(text)
    if "verifier" not in data or "commit" not in data["verifier"]:
        raise ValueError("tests/cross_repo/workbenches-v1.json missing verifier.commit")
    data["verifier"]["commit"] = verifier
    trailing = "\n" if text.endswith("\n") else ""
    return json.dumps(data, indent=2) + trailing


def _update_participant_workflow_text(text: str, client_sha: str) -> str:
    updated, count = re.subn(
        r"(repository:\s*ProofMesh-org/proofmesh-client\s+path:\s*stable-client\s+ref:\s*)[0-9a-f]{40}\b",
        rf"\g<1>{client_sha}",
        text,
    )
    if count != 1:
        raise ValueError(f"expected exactly 1 stable Client ref in participant-v3.yml, found {count}")
    return updated


def _update_compose_text(text: str, participant_tag: str) -> str:
    updated, count = re.subn(
        r"^(\s+image:\s+ghcr\.io/proofmesh-org/proofmesh-verifier:)participant-v3\.\d+\.\d+$",
        rf"\g<1>{participant_tag}",
        text,
        flags=re.M,
    )
    if count != 1:
        raise ValueError(
            f"expected exactly 1 proofmesh-verifier image line in deploy/verifier/compose.yml, found {count}"
        )
    return updated


def _update_check_image_pull_text(text: str, participant_tag: str) -> str:
    updated, count = re.subn(
        r'^(DEFAULT_IMAGE\s*=\s*"ghcr\.io/proofmesh-org/proofmesh-verifier:)participant-v3\.\d+\.\d+(")$',
        rf"\g<1>{participant_tag}\g<2>",
        text,
        flags=re.M,
    )
    if count != 1:
        raise ValueError(
            f"expected exactly 1 DEFAULT_IMAGE line in scripts/check_image_pull.py, found {count}"
        )
    return updated


def default_gh_api(endpoint: str, *, retries: int = 3, backoff_secs: float = 1.5) -> dict[str, Any]:
    last_err = ""
    for attempt in range(1, max(retries, 1) + 1):
        try:
            raw = subprocess.check_output(
                ["gh", "api", endpoint],
                text=True,
                stderr=subprocess.PIPE,
            )
            return json.loads(raw)
        except FileNotFoundError as exc:
            raise RuntimeError("gh CLI is required for network pin resolution/verification") from exc
        except subprocess.CalledProcessError as exc:
            last_err = exc.stderr.strip() or str(exc)
            if attempt < retries:
                time.sleep(backoff_secs * attempt)
                continue
            raise RuntimeError(
                f"gh api {endpoint} failed after {retries} attempt(s): {last_err}"
            ) from exc
    raise RuntimeError(f"gh api {endpoint} failed: {last_err}")


def resolve_branch_tip(
    repo: str, ref: str = "main", gh_api: Callable[[str], dict[str, Any]] = default_gh_api
) -> str:
    payload = gh_api(f"repos/{repo}/commits/{ref}")
    return validate_sha40(f"{repo}@{ref}", str(payload.get("sha", "")))


def verify_main_ancestry(
    pins: dict[str, Any],
    workbenches: dict[str, Any],
    gh_api: Callable[[str], dict[str, Any]] = default_gh_api,
) -> None:
    checks: list[tuple[str, str]] = [
        ("ProofMesh-org/proofmesh-client", pins["client"]),
        ("ProofMesh-org/proofmesh-web", pins["web"]),
        ("ProofMesh-org/ProofMesh-Verifier", pins["verifier"]),
        (pins["goldbach_baseline"]["repo"], pins["goldbach_baseline"]["commit"]),
    ]
    for key in ("bench_725", "bench_lean4", "verifier"):
        checks.append((workbenches[key]["repo"], workbenches[key]["commit"]))

    seen: set[tuple[str, str]] = set()
    for repo, sha in checks:
        if (repo, sha) in seen:
            continue
        seen.add((repo, sha))
        payload = gh_api(f"repos/{repo}/compare/main...{sha}")
        status = payload.get("status")
        if status not in ("identical", "behind"):
            raise ValueError(
                f"pinned commit {repo}@{sha} is not an ancestor of main (status={status})"
            )


def verify_compose_parity(
    compose_text: str,
    client_sha: str,
    *,
    client_compose_path: Path | None = None,
    gh_api: Callable[[str], dict[str, Any]] = default_gh_api,
) -> None:
    if client_compose_path is not None:
        remote_text = client_compose_path.read_text(encoding="utf-8").replace("\r\n", "\n")
        source_desc = str(client_compose_path)
    else:
        payload = gh_api(
            f"repos/ProofMesh-org/proofmesh-client/contents/proofmesh_client/installers/compose.yml?ref={client_sha}"
        )
        encoded = payload.get("content")
        if not isinstance(encoded, str):
            raise ValueError(
                f"unable to read compose.yml from proofmesh-client@{client_sha}"
            )
        remote_text = base64.b64decode(encoded).decode("utf-8").replace("\r\n", "\n")
        source_desc = f"ProofMesh-org/proofmesh-client@{client_sha}:proofmesh_client/installers/compose.yml"
    local_norm = compose_text.replace("\r\n", "\n")
    if local_norm != remote_text:
        raise ValueError(
            "deploy/verifier/compose.yml differs from "
            f"{source_desc}. Update and pin proofmesh-client first before changing participant-tag."
        )


def compute_updates(
    root: Path,
    target: ReleaseSnapshot,
    update_recommended: bool = False,
) -> dict[str, tuple[str, str, bool]]:
    """Compute desired text for all managed files.

    Returns mapping: rel_path -> (new_text, original_eol, changed).
    """
    workspace_crates = discover_workspace_crates(root)
    results: dict[str, tuple[str, str, bool]] = {}

    def stage(rel: str, transform: Callable[[str], str]) -> None:
        old_text, eol = _read_with_eol(root / rel)
        new_text = transform(old_text)
        results[rel] = (new_text, eol, new_text != old_text)

    stage("pyproject.toml", lambda t: _replace_toml_section_version(t, "[project]", target.version))
    stage(
        "rust/Cargo.toml",
        lambda t: _replace_toml_section_version(t, "[workspace.package]", target.version),
    )
    stage(
        "rust/Cargo.lock",
        lambda t: _update_cargo_lock_text(t, workspace_crates, target.version),
    )
    stage(
        "rust/crates/pm-domain/src/lib.rs",
        lambda t: _update_lib_rs_text(
            t,
            target.version,
            target.recommended_client_version if update_recommended else None,
        ),
    )
    stage(
        "deploy/production/release.json",
        lambda t: _update_release_json_text(t, target.client, target.web, target.verifier),
    )
    stage(
        "tests/cross_repo/workbenches-v1.json",
        lambda t: _update_workbenches_json_text(t, target.verifier),
    )
    stage(
        ".github/workflows/participant-v3.yml",
        lambda t: _update_participant_workflow_text(t, target.client),
    )
    stage(
        "deploy/verifier/release-tag",
        lambda t: target.participant_tag + ("\n" if t.endswith("\n") else ""),
    )
    stage(
        "deploy/verifier/compose.yml",
        lambda t: _update_compose_text(t, target.participant_tag),
    )
    stage(
        "scripts/check_image_pull.py",
        lambda t: _update_check_image_pull_text(t, target.participant_tag),
    )
    return results


def validate_staged_updates(
    root: Path,
    updates: dict[str, tuple[str, str, bool]],
    expected_version: str,
) -> None:
    """Validate proposed updates using deploy/production/plan.py without touching root."""
    plan_mod = _load_plan_module(root)
    with tempfile.TemporaryDirectory(prefix="pm-release-prep-") as tmp:
        stage_root = Path(tmp)
        for rel, (new_text, eol, _) in updates.items():
            dst = stage_root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            _write_with_eol(dst, new_text, eol)
        for rel in READONLY_PLAN_FILES:
            src = root / rel
            dst = stage_root / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(src.read_bytes())
        # Copy workspace member Cargo.toml files for Cargo.lock discovery check.
        cargo_toml = tomllib.loads((root / "rust/Cargo.toml").read_text(encoding="utf-8"))
        for member in cargo_toml.get("workspace", {}).get("members", []):
            src = root / "rust" / member / "Cargo.toml"
            dst = stage_root / "rust" / member / "Cargo.toml"
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_bytes(src.read_bytes())

        resolved_version = plan_mod.release_version(stage_root)
        if resolved_version != expected_version:
            raise ValueError(
                f"plan.release_version returned {resolved_version}, expected {expected_version}"
            )
        plan_mod.plan(stage_root)
        check_cargo_lock(stage_root, expected_version)


def render_summary_markdown(result: PrepResult) -> str:
    def _short(sha: str) -> str:
        return f"`{sha[:12]}`"

    def _row(label: str, old: str, new: str, is_sha: bool = True) -> str:
        changed = old != new
        status = "**CHANGED**" if changed else "unchanged"
        old_s = _short(old) if is_sha else f"`{old}`"
        new_s = _short(new) if is_sha else f"`{new}`"
        return f"| {label} | {old_s} | {new_s} | {status} |"

    mode_badge = "DRY-RUN PREVIEW" if result.dry_run else "APPLIED"
    tag_note = f"`v{result.latest_tag}`" if result.latest_tag else "_none detected_"
    lines = [
        f"## ProofMesh Release v{result.target_version} ({mode_badge})",
        "",
        f"- **Engine version**: `{result.previous_version}` -> **`{result.target_version}`** (latest git tag: {tag_note})",
        f"- **BOM & Cargo.lock validation**: PASS (`deploy/production/plan.py` + workspace `Cargo.lock`)",
        f"- **Main-branch ancestry check**: {'PASS' if result.ancestry_verified else 'skipped (offline/disabled)'}",
        f"- **Participant compose.yml parity**: {'PASS' if result.compose_parity_verified else 'skipped (offline/disabled)'}",
        "",
        "### Component Pin Matrix",
        "",
        "| Component | Previous | Target | Status |",
        "| --- | --- | --- | --- |",
        _row("Engine version", result.previous.version, result.target.version, is_sha=False),
        _row(
            "Recommended client min",
            result.previous.recommended_client_version,
            result.target.recommended_client_version,
            is_sha=False,
        ),
        _row("proofmesh-client", result.previous.client, result.target.client),
        _row("proofmesh-web", result.previous.web, result.target.web),
        _row("ProofMesh-Verifier", result.previous.verifier, result.target.verifier),
        _row(
            "Participant v3 image tag",
            result.previous.participant_tag,
            result.target.participant_tag,
            is_sha=False,
        ),
        "",
        "### Updated Files",
        "",
    ]
    if result.updated_files:
        for rel in result.updated_files:
            lines.append(f"- `{rel}`")
    else:
        lines.append("- _No file changes required._")

    lines.extend(["", "### Post-Release Operations Checklist", ""])
    if "verifier" in result.changed_components:
        lines.extend(
            [
                f"- [ ] **Independent Verifier Server CHANGED** (`{result.previous.verifier[:12]}` -> `{result.target.verifier[:12]}`). After `Production` completes, verify `ProofMesh-Verifier` `main` matches `{result.target.verifier}` and run:",
                "  ```bash",
                "  gh workflow run deploy-production.yml -R ProofMesh-org/ProofMesh-Verifier --ref main",
                "  ```",
                "  Drain `/v1/stats` (`queued_jobs`, `queued_draft_jobs`, `leased_jobs` == 0) before approving `prod-deploy`.",
            ]
        )
    else:
        lines.append(
            f"- [x] **Independent Verifier Server unchanged** (`{result.target.verifier[:12]}`): no Verifier Server redeploy required."
        )

    if "participant_tag" in result.changed_components:
        lines.extend(
            [
                f"- [ ] **Participant v3 image tag CHANGED** (`{result.previous.participant_tag}` -> `{result.target.participant_tag}`). After `Production` publishes the fixed tag and health checks pass, promote `:participant-v3`:",
                "  ```bash",
                f"  gh workflow run participant-v3.yml -R ProofMesh-org/ProofMesh --ref main -f version_tag=\"{result.target.participant_tag}\"",
                "  ```",
            ]
        )
    else:
        lines.append(
            f"- [x] **Participant v3 image tag unchanged** (`{result.target.participant_tag}`): `Production` will reuse the existing GHCR digest."
        )

    lines.extend(
        [
            "- [ ] Record post-release verification in the release log per `deploy/production/README.md`.",
            "- [ ] Optional downstream sync: update `proofmesh-daemon/release-pins.json` with the merged `main` engine commit and updated component SHAs.",
            "",
        ]
    )
    return "\n".join(lines)


def prepare_release(
    root: Path,
    *,
    bump: str | None = None,
    version: str | None = None,
    keep_version: bool = False,
    recommended_client_version: str | None = None,
    client_sha: str | None = None,
    web_sha: str | None = None,
    verifier_sha: str | None = None,
    participant_tag: str | None = None,
    sync_client: bool = False,
    sync_web: bool = False,
    sync_verifier: bool = False,
    verify_ancestry: bool = False,
    check_compose_parity: bool = False,
    client_compose_path: Path | None = None,
    ignore_tags: bool = False,
    dry_run: bool = False,
    gh_api: Callable[[str], dict[str, Any]] = default_gh_api,
) -> PrepResult:
    if sum(bool(x) for x in (bump, version, keep_version)) != 1:
        raise ValueError("specify exactly one of --bump, --version, or --keep-version")

    previous = read_snapshot(root)
    latest_tag = None if ignore_tags else latest_semver_tag(root)

    if keep_version:
        target_version = previous.version
        parse_semver(target_version)
    elif bump is not None:
        base_version = previous.version
        if latest_tag is not None and parse_semver(latest_tag) > parse_semver(base_version):
            base_version = latest_tag
        target_version = bump_semver(base_version, bump)
    else:
        assert version is not None
        parse_semver(version)
        target_version = version.strip()
        if latest_tag is not None and parse_semver(target_version) <= parse_semver(latest_tag):
            raise ValueError(
                f"target version {target_version} must be strictly greater than latest release tag v{latest_tag}"
            )

    if recommended_client_version is not None:
        parse_semver(recommended_client_version)
        target_rec_client = recommended_client_version.strip()
    else:
        target_rec_client = previous.recommended_client_version

    def _resolve_pin(
        name: str, explicit: str | None, sync_flag: bool, fallback: str
    ) -> str:
        if explicit:
            return validate_sha40(name, explicit)
        if sync_flag:
            return resolve_branch_tip(COMPONENT_REPOS[name], "main", gh_api=gh_api)
        return validate_sha40(name, fallback)

    target_client = _resolve_pin("client", client_sha, sync_client, previous.client)
    target_web = _resolve_pin("web", web_sha, sync_web, previous.web)
    target_verifier = _resolve_pin("verifier", verifier_sha, sync_verifier, previous.verifier)
    target_tag = (
        validate_participant_tag(participant_tag)
        if participant_tag
        else validate_participant_tag(previous.participant_tag)
    )

    if target_verifier != previous.verifier and target_tag == previous.participant_tag:
        raise ValueError(
            f"ProofMesh-Verifier pin changed ({previous.verifier[:12]} -> {target_verifier[:12]}) "
            f"while participant-tag remained {target_tag!r}. Bump --participant-tag and update "
            "proofmesh-client's compose.yml template first so deploy/production/image.sh does not "
            "reject reusing the existing immutable tag."
        )

    target = ReleaseSnapshot(
        version=target_version,
        recommended_client_version=target_rec_client,
        client=target_client,
        web=target_web,
        verifier=target_verifier,
        participant_tag=target_tag,
    )

    updates = compute_updates(
        root,
        target,
        update_recommended=(recommended_client_version is not None),
    )

    # Validate BOM + version + Cargo.lock invariants on staged copy before writing anything.
    validate_staged_updates(root, updates, target_version)

    if verify_ancestry:
        pins_obj = json.loads(updates["deploy/production/release.json"][0])
        wb_obj = json.loads(updates["tests/cross_repo/workbenches-v1.json"][0])
        verify_main_ancestry(pins_obj, wb_obj, gh_api=gh_api)

    if check_compose_parity:
        verify_compose_parity(
            updates["deploy/verifier/compose.yml"][0],
            target_client,
            client_compose_path=client_compose_path,
            gh_api=gh_api,
        )

    updated_files = [rel for rel, (_, _, changed) in updates.items() if changed]
    if not dry_run:
        for rel in updated_files:
            new_text, eol, _ = updates[rel]
            _write_with_eol(root / rel, new_text, eol)
        # Re-verify live workspace directly through plan.py & Cargo.lock checker.
        plan_mod = _load_plan_module(root)
        assert plan_mod.release_version(root) == target_version
        plan_mod.plan(root)
        check_cargo_lock(root, target_version)

    changed_components: list[str] = []
    if previous.version != target.version:
        changed_components.append("engine")
    if previous.client != target.client:
        changed_components.append("client")
    if previous.web != target.web:
        changed_components.append("web")
    if previous.verifier != target.verifier:
        changed_components.append("verifier")
    if previous.participant_tag != target.participant_tag:
        changed_components.append("participant_tag")

    return PrepResult(
        dry_run=dry_run,
        previous_version=previous.version,
        latest_tag=latest_tag,
        target_version=target_version,
        previous=previous,
        target=target,
        changed_components=changed_components,
        updated_files=updated_files,
        ancestry_verified=verify_ancestry,
        compose_parity_verified=check_compose_parity,
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Atomically synchronize ProofMesh release versions, Cargo.lock, and cross-repo BOM pins."
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=ROOT,
        help="Path to the ProofMesh repository root (default: auto-detected).",
    )
    ver_group = parser.add_mutually_exclusive_group()
    ver_group.add_argument(
        "--bump",
        choices=("patch", "minor", "major"),
        help="Bump version from max(current workspace version, latest vX.Y.Z git tag).",
    )
    ver_group.add_argument(
        "--version",
        help="Explicit target SemVer (X.Y.Z), strictly greater than latest vX.Y.Z git tag.",
    )
    ver_group.add_argument(
        "--keep-version",
        action="store_true",
        help="Keep current workspace version (useful for pin-only updates or --check-only).",
    )
    parser.add_argument(
        "--check-only",
        action="store_true",
        help="Validate current BOM, versions, and Cargo.lock without changing files.",
    )
    parser.add_argument("--recommended-client-version", help="Optional RECOMMENDED_CLIENT_VERSION (X.Y.Z).")
    parser.add_argument("--client", help="Explicit 40-char commit SHA for proofmesh-client.")
    parser.add_argument("--web", help="Explicit 40-char commit SHA for proofmesh-web.")
    parser.add_argument("--verifier", help="Explicit 40-char commit SHA for ProofMesh-Verifier.")
    parser.add_argument("--participant-tag", help="Explicit participant image tag (participant-v3.X.Y).")
    parser.add_argument("--sync-client", action="store_true", help="Resolve latest main SHA of proofmesh-client via gh api.")
    parser.add_argument("--sync-web", action="store_true", help="Resolve latest main SHA of proofmesh-web via gh api.")
    parser.add_argument("--sync-verifier", action="store_true", help="Resolve latest main SHA of ProofMesh-Verifier via gh api.")
    parser.add_argument("--sync-all", action="store_true", help="Shorthand for --sync-client --sync-web --sync-verifier.")
    parser.add_argument(
        "--verify-main-ancestry",
        action="store_true",
        help="Verify all pinned cross-repo commits are ancestors of main via gh api (mirrors bom-drift.yml).",
    )
    parser.add_argument(
        "--check-compose-parity",
        action="store_true",
        help="Verify deploy/verifier/compose.yml byte-matches pinned proofmesh-client compose.yml.",
    )
    parser.add_argument(
        "--client-compose-path",
        type=Path,
        help="Optional local path to proofmesh-client compose.yml for offline parity verification.",
    )
    parser.add_argument(
        "--ignore-tags",
        action="store_true",
        help="Ignore local git v* tags when computing or guarding version.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Compute, validate via plan.py, and report without modifying any workspace files.",
    )
    parser.add_argument("--summary-out", type=Path, help="Write Markdown release summary to this path.")
    parser.add_argument("--json-out", type=Path, help="Write structured JSON result to this path.")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    root = args.root.resolve()

    if args.check_only:
        plan_mod = _load_plan_module(root)
        current_ver = plan_mod.release_version(root)
        plan_mod.plan(root)
        check_cargo_lock(root, current_ver)
        if args.verify_main_ancestry:
            pins_obj = json.loads((root / "deploy/production/release.json").read_text(encoding="utf-8"))
            wb_obj = json.loads((root / "tests/cross_repo/workbenches-v1.json").read_text(encoding="utf-8"))
            verify_main_ancestry(pins_obj, wb_obj)
        if args.check_compose_parity:
            pins_obj = json.loads((root / "deploy/production/release.json").read_text(encoding="utf-8"))
            compose_text, _ = _read_with_eol(root / "deploy/verifier/compose.yml")
            verify_compose_parity(
                compose_text,
                pins_obj["client"],
                client_compose_path=args.client_compose_path,
            )
        print(f"RELEASE CHECK OK (version={current_ver})")
        return 0

    result = prepare_release(
        root,
        bump=args.bump,
        version=args.version,
        keep_version=args.keep_version,
        recommended_client_version=args.recommended_client_version,
        client_sha=args.client,
        web_sha=args.web,
        verifier_sha=args.verifier,
        participant_tag=args.participant_tag,
        sync_client=args.sync_client or args.sync_all,
        sync_web=args.sync_web or args.sync_all,
        sync_verifier=args.sync_verifier or args.sync_all,
        verify_ancestry=args.verify_main_ancestry,
        check_compose_parity=args.check_compose_parity,
        client_compose_path=args.client_compose_path,
        ignore_tags=args.ignore_tags,
        dry_run=args.dry_run,
    )

    summary = render_summary_markdown(result)
    if args.summary_out:
        args.summary_out.parent.mkdir(parents=True, exist_ok=True)
        args.summary_out.write_text(summary, encoding="utf-8")
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(asdict(result), indent=2) + "\n", encoding="utf-8")

    print(summary)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (ValueError, RuntimeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        raise SystemExit(1)
