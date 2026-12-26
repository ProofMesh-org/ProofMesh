"""Contract and offline behavioral tests for the decoupled publish pipeline and zero-SSH mandatory Verifier force-upgrade."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[1]
linux = pytest.mark.skipif(sys.platform == "win32", reason="Linux bash runtime")


def _load_production_workflow() -> dict:
    return yaml.load(
        (ROOT / ".github/workflows/production.yml").read_text(encoding="utf-8"),
        Loader=yaml.BaseLoader,
    )


def test_decoupled_publish_dag_and_least_privilege_isolation():
    wf = _load_production_workflow()
    jobs = wf["jobs"]

    # Expected 5-stage decoupled DAG after release-gate.
    assert "publish" not in jobs
    assert set(jobs["publish-verifier"]["needs"]) == {"plan", "release-gate"}
    assert set(jobs["publish-host"]["needs"]) == {"plan", "release-gate", "publish-verifier"}
    assert set(jobs["publish-channels"]["needs"]) == {"plan", "publish-host"}
    assert set(jobs["publish-release"]["needs"]) == {"plan", "publish-channels"}
    assert set(jobs["sync-daemon-pins"]["needs"]) == {"plan", "publish-release"}

    for name in ("publish-verifier", "publish-host", "publish-channels", "publish-release"):
        job = jobs[name]
        assert job["environment"] == "production"
        assert "github.event_name == 'push'" in job["if"]
        assert "refs/heads/main" in job["if"]

    # Mandatory force-upgrade: publish-verifier must never have job-level continue-on-error or opt-out var.
    assert "continue-on-error" not in jobs["publish-verifier"]
    assert "vars." not in jobs["publish-verifier"]["if"]

    # Zero SSH keys in publish-verifier: delegates SSH deployment to ProofMesh-Verifier's own prod-deploy env.
    verifier_dump = yaml.safe_dump(jobs["publish-verifier"])
    for forbidden in ("PRODUCTION_SSH_KEY", "VERIFIER_PRODUCTION_SSH_KEY", "DEPLOY_KEY"):
        assert forbidden not in verifier_dump, f"publish-verifier should not require SSH key {forbidden}"
    assert "VERIFIER_DISPATCH_TOKEN" in verifier_dump
    assert "ProofMesh-Verifier" in verifier_dump

    # Least privilege: publish-host reads proofmesh-client only; publish-channels writes v3-dist.
    host_app = next(s for s in jobs["publish-host"]["steps"] if s.get("id") == "app")
    assert host_app["with"]["permission-contents"] == "read"
    chan_app = next(s for s in jobs["publish-channels"]["steps"] if s.get("id") == "app")
    assert chan_app["with"]["permission-contents"] == "write"

    # Zero SSH / zero App token / zero Docker in publish-release.
    rel_job = jobs["publish-release"]
    assert rel_job["permissions"] == {"contents": "write"}
    rel_dump = yaml.safe_dump(rel_job)
    for forbidden in (
        "PRODUCTION_SSH_KEY",
        "VERIFIER_PRODUCTION_SSH_KEY",
        "RELEASE_APP_PRIVATE_KEY",
        "CLIENT_TOKEN",
        "docker/login-action",
    ):
        assert forbidden not in rel_dump, f"publish-release leaked {forbidden}"

    # Downstream daemon pin sync must never fail a production release.
    sync_job = jobs["sync-daemon-pins"]
    assert sync_job["continue-on-error"] == "true"
    assert "vars.DAEMON_SYNC_APP_ID" in sync_job["if"]

    # Every external action in all publish jobs must remain pinned to a full 40-char SHA.
    for name in ("publish-verifier", "publish-host", "publish-channels", "publish-release", "sync-daemon-pins"):
        for step in jobs[name]["steps"]:
            uses = step.get("uses")
            if uses:
                assert re.fullmatch(r"[A-Za-z0-9_-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}", uses), (name, uses)


def test_publish_verifier_script_dispatches_zero_ssh_mandatory_force_upgrade():
    script = (ROOT / "deploy/production/publish-verifier.sh").read_text(encoding="utf-8")
    # Must verify bundle.json & release.json alignment against workbenches-v1.json and main ancestry.
    assert "pm-verifier-lanes-linux-amd64.tar.gz.sha256" in script
    assert ".engine == $engine and .verifier == $verifier" in script
    assert "compare/main..." in script
    # Must fail closed on missing dispatch credential without requiring SSH keys.
    assert "VERIFIER_DISPATCH_TOKEN" in script
    assert "ssh " not in script
    # Must dispatch ProofMesh-Verifier deploy-production.yml unconditionally with correlation_id and wait for success.
    assert "repos/${verifier_repo}/actions/workflows/${verifier_workflow}/dispatches" in script
    assert "inputs[target_sha]=${verifier_sha}" in script
    assert "inputs[correlation_id]=${correlation_id}" in script
    assert "--jq --arg" not in script, "gh api --jq does not accept jq --arg; pipe to jq -r instead"
    assert "| jq -r --arg cid" in script
    assert 'if [[ "$conclusion" != "success" ]]' in script
    # Must verify public worker /v1/claim=401 and /v1/stats=404 smoke boundary.
    assert "/v1/claim" in script and '"401"' in script
    assert "/v1/stats" in script and '"404"' in script


def test_publish_script_phase_isolation_contracts():
    script = (ROOT / "deploy/production/publish.sh").read_text(encoding="utf-8")
    assert 'PHASE="${1:-all}"' in script
    assert "all|host|channels|release" in script
    # Channels phase must fail closed unless live Host already runs GITHUB_SHA and client_commit matches receipt.
    assert 'if [[ "$live_host" != "$GITHUB_SHA" ]]' in script
    assert 'if [[ "$client_commit" != "$expected_client_commit" ]]' in script
    # Release phase must verify receipt engine & version without calling init_ssh or init_client_git.
    release_block = script[script.index('if [[ "$PHASE" == all || "$PHASE" == release ]]; then'):]
    assert "init_ssh" not in release_block
    assert "init_client_git" not in release_block
    assert '.engine == $engine and .version == $version' in release_block


@linux
def test_publish_scripts_bash_syntax_and_fail_closed_guards(tmp_path):
    for rel in ("deploy/production/publish.sh", "deploy/production/publish-verifier.sh"):
        res = subprocess.run(["bash", "-n", str(ROOT / rel)], capture_output=True, text=True)
        assert res.returncode == 0, f"{rel}: {res.stderr}"

    # Invalid publish.sh phase exits 2 immediately.
    bad_phase = subprocess.run(
        ["bash", str(ROOT / "deploy/production/publish.sh"), "bogus"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    assert bad_phase.returncode == 2
    assert "Unsupported publish phase" in bad_phase.stderr

    # publish-verifier.sh fails closed when neither VERIFIER_DISPATCH_TOKEN nor VERIFIER_APP_TOKEN is set.
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    env = {
        "PATH": os.environ["PATH"],
        "RUNNER_TEMP": str(tmp_path),
        "GITHUB_REPOSITORY": "ProofMesh-org/ProofMesh",
        "GITHUB_REF": "refs/heads/main",
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_SHA": head,
    }
    missing_token = subprocess.run(
        ["bash", str(ROOT / "deploy/production/publish-verifier.sh")],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
    )
    assert missing_token.returncode != 0
    assert "VERIFIER_DISPATCH_TOKEN" in missing_token.stderr


@linux
def test_publish_verifier_end_to_end_mocked_dispatch_and_poll(tmp_path):
    """Exercise publish-verifier.sh end-to-end with stubbed gh/curl/tar to catch CLI argument regressions."""
    import json
    import shutil
    import tarfile

    if not shutil.which("jq"):
        pytest.skip("jq is required")

    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    rel_data = json.loads((ROOT / "deploy/production/release.json").read_text(encoding="utf-8"))
    verifier_sha = rel_data["verifier"]

    # Build a valid synthetic lanes kit matching HEAD and pinned verifier_sha.
    work_repo = tmp_path / "repo"
    work_repo.mkdir()
    for rel in (
        "deploy/production/publish-verifier.sh",
        "deploy/production/release.json",
        "tests/cross_repo/workbenches-v1.json",
    ):
        dst = work_repo / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(ROOT / rel, dst)

    kit_dir = work_repo / "candidate/production-host-verifier-lanes"
    kit_dir.mkdir(parents=True)
    bundle_file = tmp_path / "bundle.json"
    bundle_file.write_text(json.dumps({"engine": head, "verifier": verifier_sha}), encoding="utf-8")
    kit_path = kit_dir / "pm-verifier-lanes-linux-amd64.tar.gz"
    with tarfile.open(kit_path, "w:gz") as tf:
        tf.add(bundle_file, arcname="./bundle.json")
    sha256_out = subprocess.check_output(["sha256sum", kit_path.name], cwd=kit_dir, text=True)
    (kit_dir / f"{kit_path.name}.sha256").write_text(sha256_out, encoding="utf-8")

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    poll_state = tmp_path / "poll_count"
    poll_state.write_text("0", encoding="utf-8")
    dispatched = tmp_path / "dispatched.txt"
    summary = tmp_path / "summary.md"

    git_stub = bin_dir / "git"
    git_stub.write_text(f"#!/usr/bin/env bash\necho '{head}'\n", encoding="utf-8")
    git_stub.chmod(0o755)

    gh_stub = bin_dir / "gh"
    gh_stub.write_text(
        f"""#!/usr/bin/env bash
set -euo pipefail
# Reject invalid gh api --jq --arg usage just like real gh CLI.
for a in "$@"; do
  if [[ "$a" == "--arg" ]]; then
    echo "accepts 1 arg(s), received extra --arg" >&2
    exit 1
  fi
done
case "$*" in
  *"/commits/main --jq .sha"*)
    echo "{head}"
    ;;
  *"/compare/main..."*)
    echo "identical"
    ;;
  *"/dispatches"*)
    printf '%s\\n' "$*" > "{dispatched}"
    ;;
  *"/runs?event=workflow_dispatch"*)
    cid="engine-999-1-{head[:12]}"
    printf '{{"workflow_runs":[{{"id":777888,"display_title":"Deploy Production Unified Verifier Server [%s]","html_url":"https://github.com/ProofMesh-org/ProofMesh-Verifier/actions/runs/777888"}}]}}' "$cid"
    ;;
  *"/actions/runs/777888"*)
    n=$(cat "{poll_state}")
    n=$((n + 1))
    echo "$n" > "{poll_state}"
    if [[ "$n" -eq 1 ]]; then
      echo '{{"status":"waiting","conclusion":null}}'
    else
      echo '{{"status":"completed","conclusion":"success"}}'
    fi
    ;;
  *)
    echo "Unexpected gh call: $*" >&2
    exit 1
    ;;
esac
""",
        encoding="utf-8",
    )
    gh_stub.chmod(0o755)

    curl_stub = bin_dir / "curl"
    curl_stub.write_text(
        """#!/usr/bin/env bash
case "$*" in
  *"/v1/claim"*) printf '401' ;;
  *"/v1/stats"*) printf '404' ;;
  *) exit 1 ;;
esac
""",
        encoding="utf-8",
    )
    curl_stub.chmod(0o755)

    env = {
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "RUNNER_TEMP": str(tmp_path),
        "GITHUB_REPOSITORY": "ProofMesh-org/ProofMesh",
        "GITHUB_REF": "refs/heads/main",
        "GITHUB_EVENT_NAME": "push",
        "GITHUB_SHA": head,
        "GITHUB_RUN_ID": "999",
        "GITHUB_RUN_ATTEMPT": "1",
        "GITHUB_STEP_SUMMARY": str(summary),
        "VERIFIER_APP_TOKEN": "stub-token",
        "VERIFIER_DISCOVER_INTERVAL": "0",
        "VERIFIER_POLL_INTERVAL": "0",
    }
    res = subprocess.run(
        ["bash", "deploy/production/publish-verifier.sh"],
        cwd=work_repo,
        env=env,
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, res.stderr + res.stdout
    assert "777888" in summary.read_text(encoding="utf-8")
    assert f"inputs[target_sha]={verifier_sha}" in dispatched.read_text(encoding="utf-8")

