#!/usr/bin/env python3
"""Cross-repo compatibility matrix driver for #277.

Reads the version manifest (`docs/compat-manifest.json`), walks every
combination and probes each side:

- engine: runs the #326 contract subset against `COMPAT_ENGINE_URL` (needs
  `COMPAT_CONTRACT_MEMBER_TOKEN` / `COMPAT_CONTRACT_VERIFIER_TOKEN`);
- web / client / worker: artifact presence probes for now; content and
  end-to-end probes land in slice 2 once the cross-repo artifacts exist.

Any side whose artifact is missing is reported as skipped with its reason and
does not gate the run; any side whose probe reports `failed` exits the driver
non-zero, so real compatibility regressions are never silently passed. Nothing
is ever marked measured without a passing probe.

@author 署名：406464 — 大肥鱼 @ DeepSeek Harness
"""

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO))
sys.path.insert(0, str(REPO / "scripts"))

MANIFEST = REPO / "docs" / "compat-manifest.json"


def load_manifest():
    with MANIFEST.open(encoding="utf-8") as stream:
        data = json.load(stream)
    if data.get("schema") != 1:
        raise SystemExit(f"unsupported manifest schema: {data.get('schema')}")
    return data["combinations"]


def probe_engine(combination):
    """(#326 contract subset against the engine base URL, or skip reason)."""
    url = os.environ.get(combination.get("engine_url_env") or "", "")
    if not url:
        return "skipped", "engine URL env not set"
    member = os.environ.get("COMPAT_CONTRACT_MEMBER_TOKEN", "")
    verifier = os.environ.get("COMPAT_CONTRACT_VERIFIER_TOKEN", "")
    if not member or not verifier:
        return "skipped", "contract tokens not set"
    from check_host_contract import ContractError, check_host_contract

    try:
        check_host_contract(url, member, verifier)
    except ContractError as error:
        return "failed", str(error)
    return "measured", None


def read_expected_sha256(sha_path):
    """First whitespace-separated token: accepts both the standard sha256sum
    `<hex>  <name>` sidecar and a bare `<hex>`; an empty sidecar fails the
    downstream check instead of raising."""
    parts = sha_path.read_text(encoding="ascii").split()
    return parts[0] if parts else ""


def probe_artifact(label, path_value):
    if not path_value:
        return "skipped", f"{label} artifact not registered"
    path = Path(path_value)
    if not (path.is_file() or path.is_dir()):
        return "skipped", f"{label} artifact missing: {path_value}"
    sha_path = Path(str(path) + ".sha256")
    if path.is_file() and sha_path.is_file():
        expected = read_expected_sha256(sha_path)
        actual = hashlib.sha256(path.read_bytes()).hexdigest()
        if expected != actual:
            return "failed", f"{label} artifact sha256 mismatch: {path_value}"
    return "measured", None


def artifact_for(combination, field, env_key):
    """Env override first, so repo manifests stay free of local absolute paths."""
    return os.environ.get(env_key) or combination.get(field)


def probe_web_reachable(base):
    """Reachability layer: GET index.html and manifest.json over HTTP."""
    for path in ("/index.html", "/manifest.json"):
        url = base.rstrip("/") + path
        try:
            with urllib.request.urlopen(url, timeout=10) as response:
                if response.status != 200:
                    return "failed", f"web {path} got {response.status}"
                if path == "/manifest.json":
                    json.loads(response.read().decode("utf-8"))
        except (OSError, ValueError, UnicodeDecodeError) as error:
            return "failed", f"web {path} probe failed: {error}"
    return "measured", None


def probe_web(combination):
    base = os.environ.get("COMPAT_WEB_BASE_URL")
    if base:
        return probe_web_reachable(base)
    return probe_artifact("web", artifact_for(combination, "web_artifact", "COMPAT_WEB_ARTIFACT"))


def probe_client_version(pyz_path):
    """Read-only self-check: `python -I client.pyz --version`."""
    try:
        result = subprocess.run(
            [sys.executable, "-I", pyz_path, "--version"],
            capture_output=True,
            text=True,
            timeout=30,
        )
    except subprocess.TimeoutExpired:
        return "failed", "client --version timed out after 30s"
    except OSError as error:
        return "failed", f"client --version could not run: {error}"
    if result.returncode != 0:
        return "failed", f"client --version exit {result.returncode}: {result.stderr.strip()[:120]}"
    return "measured", None


def probe_client(combination):
    artifact = artifact_for(combination, "client_artifact", "COMPAT_CLIENT_ARTIFACT")
    status, reason = probe_artifact("client", artifact)
    if status == "measured" and artifact and Path(artifact).suffix == ".pyz":
        return probe_client_version(artifact)
    return status, reason


def check_worker_artifact(path_value):
    """(status, reason) for a worker.pyz: presence, zip sanity, sha256 cross-check."""
    if not path_value:
        return "skipped", "worker artifact not registered"
    path = Path(path_value)
    if not path.is_file():
        return "skipped", f"worker artifact missing: {path_value}"
    if not zipfile.is_zipfile(path):
        return "failed", f"worker artifact is not a pyz zip: {path_value}"
    sha_path = Path(str(path) + ".sha256")
    if sha_path.is_file():
        expected = read_expected_sha256(sha_path)
        actual = hashlib.sha256(path.read_bytes()).hexdigest()
        if expected != actual:
            return "failed", f"worker.pyz sha256 mismatch: {path_value}"
    return "measured", None


def probe_worker(combination):
    path_value = combination.get("worker_artifact")
    if combination.get("worker_build"):
        # Build into a temp dir: a repo-internal output path would pollute
        # the git worktree on every run.
        with tempfile.TemporaryDirectory(prefix="compat-worker-") as out_dir:
            built = subprocess.run(
                [sys.executable, str(REPO / "scripts" / "build_worker.py"), "--out", out_dir],
                capture_output=True,
                text=True,
            )
            if built.returncode != 0:
                return "failed", f"worker build failed: {built.stderr.strip()[:200]}"
            return check_worker_artifact(str(Path(out_dir) / "worker.pyz"))
    return check_worker_artifact(path_value)


def probe_combination(combination):
    results = [("engine", probe_engine(combination))]
    results.append(("web", probe_web(combination)))
    results.append(("client", probe_client(combination)))
    results.append(("worker", probe_worker(combination)))
    return results


def render_report(combinations):
    """(report lines, any column failed). Failed columns gate the exit code;
    skipped columns do not."""
    lines = [f"{'combination':<28} {'engine':<9} {'web':<9} {'client':<9} {'worker':<9} reason"]
    any_failed = False
    for combination in combinations:
        results = probe_combination(combination)
        cells = [results[0][1][0]] + [status for _, (status, _) in results[1:]]
        if any(status == "failed" for _, (status, _) in results):
            any_failed = True
        reasons = [reason for _, (_, reason) in results if reason]
        lines.append(
            f"{combination['id']:<28} "
            + " ".join(f"{cell:<9}" for cell in cells)
            + " "
            + ("; ".join(reasons) or "-")
        )
    return "\n".join(lines), any_failed


def main():
    combinations = load_manifest()
    report, any_failed = render_report(combinations)
    print(report)
    if any_failed:
        print("matrix has failed column(s); exiting non-zero")
        raise SystemExit(1)
    print("skeleton mode: missing artifacts report skipped, nothing gated")


if __name__ == "__main__":
    main()