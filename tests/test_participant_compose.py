import json
import os
import re
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace

import pytest

import yaml

from scripts import e2e_participant


def test_production_requires_auto_close():
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    jobs = workflow["jobs"]
    assert "integration" in jobs["release-gate"]["needs"]
    step, = (s for s in jobs["integration"]["steps"] if "scripts/e2e_participant.py" in s.get("run", ""))
    assert "if" not in step and "continue-on-error" not in step
    script = step["run"]
    assert "cargo test --locked --manifest-path rust/Cargo.toml -p pm-service" in script
    assert "--test pg_refinement_keep_child --no-run" in script
    assert '--auto-close-test "$auto_close_test"' in script and "--verifier-server" in script
    args = SimpleNamespace(auto_close_test=Path("test-binary"), verifier_server=None)
    with pytest.raises(ValueError, match="requires --verifier-server"):
        e2e_participant.run(args, None)


@pytest.mark.skipif(sys.platform != "linux", reason="Linux Actions shell and FIFO")
@pytest.mark.parametrize("new_image", ["true", "false"])
@pytest.mark.parametrize(("runner", "arch"), [("X64", "amd64"), ("ARM64", "arm64")])
@pytest.mark.parametrize(("docker_rc", "cargo_rc"), [(0, 0), (37, 0), (0, 41)])
def test_production_integration_joins_image_before_lean(tmp_path, new_image, runner, arch, docker_rc, cargo_rc):
    if not shutil.which("jq"):
        pytest.skip("jq is required by the integration workflow")
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/production.yml").read_text(), Loader=yaml.BaseLoader)
    steps = workflow["jobs"]["integration"]["steps"]
    script, = (step["run"] for step in steps if "NEW_IMAGE" in step.get("env", {}))
    # Run the actual scheduling block after Worker staging. A FIFO requires Docker
    # and the verifier build to overlap, without relying on any timing margin.
    script = script[script.index('if [[ "$NEW_IMAGE"'):]
    (tmp_path / "deploy/production").mkdir(parents=True)
    (tmp_path / "deploy/production/release.json").write_text(json.dumps({
        "goldbach_baseline": {"commit": "a" * 40},
    }))
    os.mkfifo(tmp_path / "join")
    stubs = r"""
set -euo pipefail
docker() {
    echo "$1" > operation
    read -r _ < join
    touch finished
    return "$DOCKER_RC"
}
cargo() {
    if [[ "$*" == *"--bin pm-verifier-server"* ]]; then
        echo ready > join
        return "$CARGO_RC"
    elif [[ "$1" == test ]]; then
        echo '{"reason":"compiler-artifact","target":{"name":"pg_refinement_keep_child"},"profile":{"test":true},"executable":"/bin/true"}'
    fi
}
python() { test -f finished && echo "$*" > exercised; }
"""
    result = subprocess.run(
        ["bash", "-c", stubs + script], cwd=tmp_path, capture_output=True, text=True, timeout=10,
        env={"PATH": os.environ["PATH"], "RUNNER_ARCH": runner, "arch": arch, "IMAGE": "test:image",
             "NEW_IMAGE": new_image, "IMAGE_DIGEST": "sha256:" + "f" * 64, "DOCKER_RC": str(docker_rc), "CARGO_RC": str(cargo_rc)},
    )
    assert result.returncode == (docker_rc or cargo_rc), result.stderr
    assert (tmp_path / "operation").read_text().strip() == ("build" if new_image == "true" else "pull")
    executed = tmp_path / "exercised"
    if docker_rc or cargo_rc:
        assert not executed.exists()
    else:
        image = "test:image" if new_image == "true" else "test@sha256:" + "f" * 64
        assert f"--image {image}" in executed.read_text()


def test_auto_close_checks_lean_binary_and_project(monkeypatch):
    release = json.loads((e2e_participant.ROOT / "deploy/production/release.json").read_text())
    pin = release["goldbach_baseline"]["lean_toolchain"]
    version = pin.removeprefix("leanprover/lean4:v")
    monkeypatch.setattr(e2e_participant, "docker", lambda *args: f"Lean (version {version}, fixture)")
    e2e_participant.check_release_lean("candidate", pin)
    with pytest.raises(RuntimeError, match="expected"):
        e2e_participant.check_release_lean("candidate", pin + "0")
    monkeypatch.setattr(e2e_participant, "docker", lambda *args: f"Lean (version {version}0, fixture)")
    with pytest.raises(RuntimeError, match="expected"):
        e2e_participant.check_release_lean("candidate", pin)


AUTO_CLOSE_OK = (
    "\nrunning 1 test\ntest auto_close_through_mcp_and_lean ... ok\n\n"
    "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.42s\n\n"
)


def test_auto_close_requires_exact_ignored_test_and_isolated_services(monkeypatch):
    def run(command, *, env, **kwargs):
        assert command[:4] == ["binary", "--ignored", "--exact", "auto_close_through_mcp_and_lean"]
        assert env == {
            "PROOFMESH_DATABASE_URL": "test-dsn", "PROOFMESH_REQUIRE_PG_TEST": "1",
            "PM_VERIFY_URL": "test-url", "PM_VERIFY_SUBMIT_TOKEN": "submit", "PM_VERIFY_RECEIPT_KEY": "receipt",
        }
        return subprocess.CompletedProcess(command, 0, stdout=AUTO_CLOSE_OK)

    monkeypatch.setattr(subprocess, "run", run)
    e2e_participant.exercise_auto_close("binary", "test-dsn", "test-url", "submit", "receipt")


@pytest.mark.parametrize("output", [
    "", AUTO_CLOSE_OK * 2,
    "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 8 filtered out\n",
    AUTO_CLOSE_OK.replace("auto_close_through_mcp_and_lean", "another_test"),
    AUTO_CLOSE_OK.replace("1 passed", "2 passed"),
    AUTO_CLOSE_OK.replace("0 failed", "1 failed"),
    AUTO_CLOSE_OK.replace("0 ignored", "1 ignored"),
])
def test_auto_close_rejects_misleading_zero_exit_status(monkeypatch, output):
    monkeypatch.setattr(subprocess, "run", lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, stdout=output))
    with pytest.raises(RuntimeError, match="exactly one"):
        e2e_participant.exercise_auto_close("binary", "dsn", "url", "submit", "receipt")


def test_auto_close_propagates_test_failure(monkeypatch):
    monkeypatch.setattr(subprocess, "run", lambda cmd, **kw: subprocess.CompletedProcess(cmd, 101, stdout=AUTO_CLOSE_OK))
    with pytest.raises(subprocess.CalledProcessError):
        e2e_participant.exercise_auto_close("binary", "dsn", "url", "submit", "receipt")


def test_auto_close_stops_on_stalled_verifier(monkeypatch):
    def stalled(command, *, timeout, **kwargs):
        raise subprocess.TimeoutExpired(command, timeout)

    monkeypatch.setattr(subprocess, "run", stalled)
    with pytest.raises(subprocess.TimeoutExpired):
        e2e_participant.exercise_auto_close("binary", "dsn", "url", "submit", "receipt")


def test_participant_compose_matches_worker():
    root = Path(__file__).resolve().parents[1]
    service = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())["services"]["verifier"]
    assert service["command"] == ["--service"]
    assert service["read_only"] is True
    assert service["cap_drop"] == ["ALL"]
    assert service["security_opt"] == ["no-new-privileges:true"]
    assert service["environment"]["PM_VERIFY_URL"].startswith("${PM_VERIFY_URL:?")
    assert service["environment"]["PM_VERIFY_WORKER_TOKEN"].startswith("${PM_VERIFY_WORKER_TOKEN:?")
    assert service["environment"]["PM_VERIFY_WORKER_ID"] == "${PM_VERIFY_WORKER_ID:-}"
    assert service["environment"]["PM_VERIFY_WORKSPACE_LOCK"] == "${PM_VERIFY_WORKSPACE_LOCK:-/tmp/proofmesh-workspace.lock}"
    assert "PROOFMESH_TOKEN" not in service["environment"]
    assert "PROOFMESH_URL" not in service["environment"]
    probe = service["healthcheck"]["test"]
    assert probe == ["CMD", "/opt/proofmesh/pm-worker", "--healthcheck"]
    assert "python" not in " ".join(probe).lower() and "TOKEN" not in " ".join(probe)
    compose = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())
    assert set(compose["services"]) == {"verifier"}
    assert "watchtower" not in compose["services"]
    assert service["stop_grace_period"] == "780s"
    assert service["environment"]["PM_VERIFY_DRAIN_TIMEOUT_SECS"] == "${PM_VERIFY_DRAIN_TIMEOUT_SECS:-750}"
    assert re.fullmatch(
        r"ghcr\.io/proofmesh-org/proofmesh-verifier:participant-v3\.\d+\.\d+",
        service["image"],
    ), service["image"]


@pytest.mark.skipif(sys.platform != "linux", reason="Linux participant image")
def test_participant_entrypoint_disables_core_dumps():
    root = Path(__file__).resolve().parents[1]
    script = (root / "deploy/verifier/participant-entrypoint.sh").read_text()
    # Replace only the worker executable. Check the limits inherited across exec.
    probe = script.replace("/opt/proofmesh/pm-worker", '"$TEST_WORKER"')
    env = dict(os.environ, TEST_WORKER=sys.executable, PM_VERIFY_LEAN_TOOLCHAIN="test",
               PM_VERIFY_LAKE_MANIFEST_SHA256="test", PM_VERIFY_PROJECT_REVISION="test")
    result = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c",
         "import resource; print(resource.getrlimit(resource.RLIMIT_CORE))"],
        env=env, check=True, capture_output=True, text=True,
    )
    assert result.stdout.strip() == "(0, 0)"

    # When PM_VERIFY_PLANS is set (volunteer draft mode), PM_VERIFY_LEAN_* must not be exported.
    plans_env = {k: v for k, v in os.environ.items() if not k.startswith("PM_VERIFY_LEAN_")}
    plans_env.update(TEST_WORKER=sys.executable, PM_VERIFY_PLANS="/tmp/plans")
    plans_res = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c",
         "import os; print([k for k in os.environ if k.startswith('PM_VERIFY_LEAN_')])"],
        env=plans_env, check=True, capture_output=True, text=True,
    )
    assert plans_res.stdout.strip() == "[]"


def test_participant_publish_channel_and_permissions():
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)
    assert workflow["on"]["workflow_dispatch"]["inputs"]["version_tag"]["required"] == "true"
    assert workflow["permissions"] == {"contents": "read"}
    client = next(step for step in workflow["jobs"]["test"]["steps"]
                  if step.get("with", {}).get("repository") == "ProofMesh-org/proofmesh-client")
    assert client["with"]["path"] == "stable-client"
    assert client["with"]["ref"] == json.loads((root / "deploy/production/release.json").read_text())["client"]
    dev_client = next(step for step in workflow["jobs"]["test"]["steps"]
                      if step.get("with", {}).get("path") == "client")
    assert dev_client["with"]["repository"] == "ProofMesh-org/proofmesh-client"
    assert re.fullmatch(r"[0-9a-f]{40}", dev_client["with"]["ref"])
    assert dev_client["with"]["persist-credentials"] == "false"
    exercise = next(step for step in workflow["jobs"]["test"]["steps"]
                    if step.get("name") == "Exercise the DEV installer against the same candidate")
    assert "scripts/check_dev_compose.py" in exercise["run"]
    assert client["with"]["persist-credentials"] == "false"
    publish = workflow["jobs"]["publish"]
    assert publish["needs"] == ["test", "release-request"]
    assert publish["if"] == "needs.release-request.outputs.tag != ''"
    request = workflow["jobs"]["release-request"]
    assert "github.event.repository.default_branch == 'main'" in request["if"]
    assert "github.event_name == 'push' && github.ref == 'refs/heads/dev'" in request["if"]
    assert "vars.ENABLE_PARTICIPANT_V3_DEV == 'true'" in request["if"]
    installer = workflow["jobs"]["dev-installer"]
    assert installer["needs"] == "publish"
    assert installer["if"] == (
        "github.event_name == 'push' && github.ref == 'refs/heads/dev' && "
        "vars.ENABLE_PARTICIPANT_V3_DEV == 'true'"
    )
    assert installer["permissions"] == {"contents": "write"}
    assert publish["permissions"] == {"contents": "read", "packages": "write"}
    tag = (root / "deploy/verifier/release-tag").read_text().strip()
    compose = yaml.safe_load((root / "deploy/verifier/compose.yml").read_text())
    assert compose["services"]["verifier"]["image"] == f"ghcr.io/proofmesh-org/proofmesh-verifier:{tag}"
    steps = publish["steps"]
    check = next(i for i, step in enumerate(steps) if "REQUESTED_TAG" in step.get("env", {}))
    login = next(i for i, step in enumerate(steps) if step.get("uses", "").startswith("docker/login-action"))
    assert check < login
    assert '[[ "$image" == "ghcr.io/proofmesh-org/proofmesh-verifier:$REQUESTED_TAG" ]]' in steps[check]["run"]


@pytest.mark.skipif(sys.platform == "win32", reason="GitHub Actions Linux shell")
def test_dev_and_main_cannot_publish_each_others_image(tmp_path):
    root = Path(__file__).resolve().parents[1]
    jobs = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)["jobs"]
    check = next(step for step in jobs["publish"]["steps"] if "REQUESTED_TAG" in step.get("env", {}))
    revision = "a1" * 20
    stable = (root / "deploy/verifier/release-tag").read_text().strip()
    dev = f"participant-v3-dev-{revision}"
    compose = tmp_path / "deploy/verifier/compose.yml"
    compose.parent.mkdir(parents=True)
    compose.write_bytes((root / "deploy/verifier/compose.yml").read_bytes())
    output = tmp_path / "output"
    env = dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_SHA=revision,
               GITHUB_ENV=str(output), GITHUB_OUTPUT=str(output), GITHUB_REF="refs/heads/dev")
    request = jobs["release-request"]["steps"][-1]["run"]
    subprocess.run(["bash", "-c", request], cwd=tmp_path, env=env, check=True)
    assert output.read_text().strip() == f"tag={dev}"
    for branch, tag, allowed in [("dev", dev, True), ("main", stable, True), ("dev", stable, False),
                                 ("main", dev, False), ("dev", dev[:-1] + "0", False)]:
        output.write_text("")
        env.update(GITHUB_REF=f"refs/heads/{branch}", REQUESTED_TAG=tag)
        result = subprocess.run(["bash", "-c", check["run"]], cwd=tmp_path, env=env)
        assert (result.returncode == 0) == allowed
        expected = f"IMAGE=ghcr.io/proofmesh-org/proofmesh-verifier:{tag}" if allowed else ""
        assert output.read_text().strip() == expected


@pytest.mark.skipif(sys.platform != "linux", reason="GitHub Actions Linux shell and jq")
def test_dev_installer_migration_and_replays(tmp_path):
    root = Path(__file__).resolve().parents[1]
    jobs = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)["jobs"]
    script = next(s["run"] for s in jobs["dev-installer"]["steps"] if "git commit-tree" in s.get("run", ""))
    origin = tmp_path / "origin.git"
    repo = tmp_path / "checkout"
    dist = repo / "dist"
    dist.mkdir(parents=True)
    env = dict(PATH=os.environ["PATH"], HOME=str(tmp_path), GIT_ALLOW_PROTOCOL="file",
               GITHUB_EVENT_NAME="push", GITHUB_REF="refs/heads/dev")

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=env, text=True).strip()

    def bundle(sha):
        (dist / "client-bundle.json").write_text(json.dumps(dict(channel="dev", engine_commit=sha)))

    git("init", "-q", "--bare", str(origin))
    git("init", "-q", "-b", "dev")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.invalid")
    git("remote", "add", "origin", str(origin))
    git("commit", "--allow-empty", "-qm", "dev base")
    base = git("rev-parse", "HEAD")
    old_engine = "a0" * 20  # Only the old manifest survived the dev reset.
    bundle(old_engine)
    git("add", "dist")
    tree = git("write-tree", "--prefix=dist/")
    git("reset", "-q", "--", "dist")
    unknown = git("commit-tree", tree, "-m", "same manifest, unreviewed tip")
    legacy = git("commit-tree", tree, "-p", unknown, "-m", "reviewed tip")
    git("commit", "--allow-empty", "-qm", "recovery")
    recovery = git("rev-parse", "HEAD")
    git("push", "-q", "origin", "dev", f"{unknown}:refs/heads/v3-dev-dist")
    script = (script.replace("56fa7fc30e3d85dcf459dc71abc279d185687e46", legacy)
              .replace("6472db866303480bc4a30059ada8511e31413338", old_engine)
              .replace("ed8f2fda0f5f2401f415e423f6d9797d662c10dd", base))

    def publish(sha, allowed):
        bundle(sha)
        with tempfile.TemporaryDirectory(dir=tmp_path) as runner:
            result = subprocess.run(["bash", "-c", script], cwd=repo,
                                    env=dict(env, GITHUB_SHA=sha, RUNNER_TEMP=runner))
        assert (result.returncode == 0) == allowed
        assert git("--git-dir", str(origin), "rev-parse", "dev") == git("rev-parse", "dev")
        return git("--git-dir", str(origin), "rev-parse", "v3-dev-dist")

    assert publish(recovery, False) == unknown
    git("push", "-q", "origin", f"{legacy}:refs/heads/v3-dev-dist")
    assert publish(base, False) == legacy
    migrated = publish(recovery, True)
    assert git("rev-parse", f"{migrated}^") == legacy
    assert json.loads(git("show", f"{migrated}:client-bundle.json"))["engine_commit"] == recovery

    git("commit", "--allow-empty", "-qm", "new engine")
    git("push", "-q", "origin", "dev")
    latest = git("rev-parse", "HEAD")
    updated = publish(latest, True)
    assert git("rev-parse", f"{updated}^") == migrated
    assert publish(recovery, False) == updated
    assert publish(latest, True) == updated
    (dist / "client.pyz").write_bytes(b"changed artifact")
    assert publish(latest, False) == updated


@pytest.mark.skipif(sys.platform != "linux", reason="Linux participant image")
def test_participant_entrypoint_accepts_token_file_without_env_token():
    root = Path(__file__).resolve().parents[1]
    script = (root / "deploy/verifier/participant-entrypoint.sh").read_text()
    probe = script.replace("/opt/proofmesh/pm-worker", '"$TEST_WORKER"')
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in {"PM_VERIFY_WORKER_TOKEN", "PM_VERIFY_PLANS"}
    }
    env.update(
        TEST_WORKER=sys.executable,
        PM_VERIFY_WORKER_TOKEN_FILE="/run/secrets/draft_pat",
        PM_VERIFY_DRAIN_TIMEOUT_SECS="750",
        PM_VERIFY_LEAN_TOOLCHAIN="test",
        PM_VERIFY_LAKE_MANIFEST_SHA256="test",
        PM_VERIFY_PROJECT_REVISION="test",
    )
    result = subprocess.run(
        [
            "/bin/sh",
            "-c",
            probe,
            "entrypoint",
            "-c",
            "import json, os, sys; print(json.dumps({"
            "'token_present': 'PM_VERIFY_WORKER_TOKEN' in os.environ, "
            "'token_file': os.environ.get('PM_VERIFY_WORKER_TOKEN_FILE'), "
            "'drain': os.environ.get('PM_VERIFY_DRAIN_TIMEOUT_SECS'), "
            "'args': sys.argv[1:]}))",
            "--service",
        ],
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    observed = json.loads(result.stdout.strip())
    assert observed == {
        "token_present": False,
        "token_file": "/run/secrets/draft_pat",
        "drain": "750",
        "args": ["--service"],
    }


def _make_docker_stub(bin_dir: Path, calls_log: Path) -> Path:
    bin_dir.mkdir(parents=True, exist_ok=True)
    stub = bin_dir / "docker"
    stub.write_text(
        r"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
with open(os.environ["DOCKER_CALLS_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")

if args[:2] == ["buildx", "build"]:
    rc = int(os.environ.get("DOCKER_BUILD_RC", "0"))
    if rc == 0 and "--push" in args and "-t" in args:
        pushed = Path(os.environ["DOCKER_CALLS_LOG"]).with_suffix(".pushed")
        pushed.write_text(args[args.index("-t") + 1], encoding="utf-8")
    sys.exit(rc)

if args[:3] == ["buildx", "imagetools", "create"]:
    sys.exit(int(os.environ.get("DOCKER_CREATE_RC", "0")))

if args[:3] == ["buildx", "imagetools", "inspect"]:
    if "--format" in args and args[args.index("--format") + 1] == "{{json .Image}}":
        rc = int(os.environ.get("DOCKER_IMAGE_RC", "0"))
        if rc != 0:
            sys.stderr.write(os.environ.get("DOCKER_IMAGE_ERR", "error"))
            sys.exit(rc)
        if "DOCKER_IMAGE_JSON" in os.environ:
            sys.stdout.write(os.environ["DOCKER_IMAGE_JSON"])
            sys.exit(0)
        default_rev = os.environ.get("DOCKER_IMAGE_REV", "")
        payload = {}
        for arch, key in [("amd64", "DOCKER_IMAGE_AMD64_REV"), ("arm64", "DOCKER_IMAGE_ARM64_REV")]:
            val = os.environ.get(key, default_rev)
            if val == "__MISSING__":
                continue
            if val == "__NULL__":
                payload[f"linux/{arch}"] = {"config": {"Labels": None}}
            elif val == "__NO_LABEL__":
                payload[f"linux/{arch}"] = {"config": {"Labels": {}}}
            else:
                payload[f"linux/{arch}"] = {"config": {"Labels": {"org.opencontainers.image.revision": val}}}
        sys.stdout.write(json.dumps(payload))
        sys.exit(0)
    if "--raw" in args:
        rc = int(os.environ.get("DOCKER_RAW_RC", "0"))
        if rc != 0:
            sys.stderr.write(os.environ.get("DOCKER_RAW_ERR", "error"))
            sys.exit(rc)
        archs = json.loads(os.environ.get("DOCKER_RAW_ARCHS", '["amd64","arm64"]'))
        sys.stdout.write(json.dumps({
            "manifests": [{"platform": {"os": "linux", "architecture": a}} for a in archs]
        }))
        sys.exit(0)
    target = args[3]
    is_alias = target.endswith(":participant-v3")
    if is_alias:
        mode = os.environ.get("DOCKER_ALIAS_MODE", "present")
        if mode == "missing":
            sys.stderr.write("ERROR: manifest unknown: manifest unknown\n")
            sys.exit(1)
        if mode == "missing_not_found":
            sys.stderr.write(f"ERROR: {target}: not found\n")
            sys.exit(1)
        if mode == "host_not_found":
            sys.stderr.write("lookup ghcr.io: host not found\n")
            sys.exit(1)
        if mode == "error":
            sys.stderr.write("ERROR: 500 Internal Server Error\n")
            sys.exit(1)
        if mode == "bad_format":
            sys.stdout.write(json.dumps("not-a-digest"))
            sys.exit(0)
        digest = os.environ["DOCKER_ALIAS_DIGEST"]
    else:
        pushed = Path(os.environ["DOCKER_CALLS_LOG"]).with_suffix(".pushed")
        is_pushed = pushed.is_file() and pushed.read_text(encoding="utf-8").strip() == target
        rc = int(os.environ.get("DOCKER_SOURCE_RC", "0"))
        if rc != 0 and not is_pushed:
            sys.stderr.write(os.environ.get("DOCKER_SOURCE_ERR", "not found"))
            sys.exit(rc)
        digest = os.environ["DOCKER_SOURCE_DIGEST"]
    sys.stdout.write(json.dumps(digest))
    sys.exit(0)

sys.stderr.write(f"unexpected docker args: {args}\n")
sys.exit(2)
""",
        encoding="utf-8",
    )
    stub.chmod(0o755)
    return stub


def test_participant_promote_stable_contract_and_guards(tmp_path):
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(), Loader=yaml.BaseLoader)
    publish = workflow["jobs"]["publish"]
    assert publish["steps"][0]["with"]["fetch-depth"] == "0"
    assert publish["outputs"] == {"digest": "${{ steps.publish.outputs.digest }}"}
    pub_step = next(s for s in publish["steps"] if s.get("id") == "publish")
    assert 'echo "digest=$verified_digest" >> "$GITHUB_OUTPUT"' in pub_step["run"]
    assert pub_step["run"].index('unique == ["amd64","arm64"]') < pub_step["run"].index("verified_digest=")

    promote = workflow["jobs"]["promote-stable"]
    assert promote["needs"] == ["test", "release-request", "publish"]
    for clause in (
        "github.repository == 'ProofMesh-org/ProofMesh'",
        "github.event_name != 'pull_request'",
        "github.ref == 'refs/heads/main'",
        "github.event.repository.default_branch == 'main'",
        "needs.publish.result == 'success'",
        "needs.release-request.outputs.tag != ''",
        "needs.publish.outputs.digest != ''",
    ):
        assert clause in promote["if"]
    assert promote["concurrency"] == {
        "group": "participant-v3-stable-alias",
        "cancel-in-progress": "false",
    }
    assert promote["permissions"] == {"contents": "read", "packages": "write"}

    steps = promote["steps"]
    guard_i = next(i for i, s in enumerate(steps) if "Guard stable promotion" in s.get("name", ""))
    record_i = next(i for i, s in enumerate(steps) if s.get("id") == "previous")
    upload_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("actions/upload-artifact"))
    login_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("docker/login-action"))
    promo_i = next(i for i, s in enumerate(steps) if "Promote exact verified digest" in s.get("name", ""))
    assert guard_i < record_i < upload_i < login_i < promo_i
    assert steps[upload_i]["with"]["path"] == "participant-v3-promotion-audit.json"
    assert "ghcr.io/proofmesh-org/proofmesh-verifier@$VERIFIED_DIGEST" in steps[promo_i]["run"]
    assert "imagetools create" in steps[promo_i]["run"]

    if sys.platform == "win32":
        return

    # Execute promote-stable bash steps against real bare git origin + stubbed docker.
    origin = tmp_path / "origin.git"
    repo = tmp_path / "repo"
    bin_dir = tmp_path / "bin"
    calls_log = tmp_path / "docker-calls.jsonl"
    _make_docker_stub(bin_dir, calls_log)

    stable_tag = (root / "deploy/verifier/release-tag").read_text().strip()
    verified_digest = "sha256:" + "ab" * 32
    previous_digest = "sha256:" + "cd" * 32
    sha = "12" * 20

    base_env = dict(
        PATH=f"{bin_dir}:{os.environ['PATH']}",
        HOME=str(tmp_path),
        GIT_ALLOW_PROTOCOL="file",
        RUNNER_TEMP=str(tmp_path),
        GITHUB_REF="refs/heads/main",
        GITHUB_SHA=sha,
        DOCKER_CALLS_LOG=str(calls_log),
        DOCKER_SOURCE_DIGEST=verified_digest,
        DOCKER_ALIAS_DIGEST=previous_digest,
    )

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=base_env, text=True).strip()

    repo.mkdir()
    git("init", "-q", "--bare", str(origin))
    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.invalid")
    git("remote", "add", "origin", str(origin))
    (repo / "deploy/verifier").mkdir(parents=True)
    (repo / "deploy/verifier/release-tag").write_text(f"{stable_tag}\n", encoding="utf-8")
    (repo / "deploy/verifier/compose.yml").write_bytes((root / "deploy/verifier/compose.yml").read_bytes())
    git("add", ".")
    git("commit", "-qm", "initial")
    git("push", "-q", "origin", "main")

    guard_script = steps[guard_i]["run"]
    record_script = steps[record_i]["run"]
    promo_script = steps[promo_i]["run"]

    def run_step(script, **extra):
        return subprocess.run(["bash", "-c", script], cwd=repo, env=dict(base_env, **extra), capture_output=True, text=True)

    # Guard accepts exact matching release.
    assert run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest).returncode == 0
    # Reject DEV tag, floating tag, invalid digest, non-main ref, digest mismatch, single-arch.
    assert run_step(guard_script, REQUESTED_TAG=f"participant-v3-dev-{sha}", VERIFIED_DIGEST=verified_digest).returncode != 0
    assert run_step(guard_script, REQUESTED_TAG="participant-v3", VERIFIED_DIGEST=verified_digest).returncode != 0
    assert run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST="sha256:bad").returncode != 0
    assert run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest, GITHUB_REF="refs/heads/dev").returncode != 0
    assert run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest, DOCKER_SOURCE_DIGEST=previous_digest).returncode != 0
    assert run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest, DOCKER_RAW_ARCHS='["amd64"]').returncode != 0

    # Stale-run guard blocks promotion once origin/main moves to a newer release-tag.
    (repo / "deploy/verifier/release-tag").write_text("participant-v3.99.0\n", encoding="utf-8")
    git("add", "deploy/verifier/release-tag")
    git("commit", "-qm", "newer release")
    git("push", "-q", "origin", "main")
    stale = run_step(guard_script, REQUESTED_TAG=stable_tag, VERIFIED_DIGEST=verified_digest)
    assert stale.returncode != 0
    assert "stale promotion" in stale.stdout + stale.stderr

    # Record previous digest: present, missing ("none"), and unexpected error (fail closed).
    gh_out = tmp_path / "gh_output"
    gh_sum = tmp_path / "gh_summary"
    for mode, expected_prev, should_pass in [
        ("present", previous_digest, True),
        ("missing", "none", True),
        ("missing_not_found", "none", True),
        ("host_not_found", None, False),
        ("error", None, False),
        ("bad_format", None, False),
    ]:
        gh_out.write_text("", encoding="utf-8")
        gh_sum.write_text("", encoding="utf-8")
        res = run_step(
            record_script,
            REQUESTED_TAG=stable_tag,
            VERIFIED_DIGEST=verified_digest,
            DOCKER_ALIAS_MODE=mode,
            GITHUB_OUTPUT=str(gh_out),
            GITHUB_STEP_SUMMARY=str(gh_sum),
        )
        assert (res.returncode == 0) == should_pass, (mode, res.stdout, res.stderr)
        if should_pass:
            audit = json.loads((repo / "participant-v3-promotion-audit.json").read_text(encoding="utf-8"))
            assert audit == {
                "alias": "ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3",
                "previous_digest": expected_prev,
                "requested_tag": stable_tag,
                "verified_digest": verified_digest,
                "github_sha": sha,
            }
            assert f"previous_digest={expected_prev}" in gh_out.read_text(encoding="utf-8")
            assert f"`{expected_prev}`" in gh_sum.read_text(encoding="utf-8")

    # Promote by exact digest and verify read-back.
    calls_log.write_text("", encoding="utf-8")
    ok = run_step(promo_script, VERIFIED_DIGEST=verified_digest, DOCKER_ALIAS_DIGEST=verified_digest)
    assert ok.returncode == 0, ok.stderr
    calls = [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines()]
    create_call = next(c for c in calls if c[:3] == ["buildx", "imagetools", "create"])
    assert create_call == [
        "buildx",
        "imagetools",
        "create",
        "-t",
        "ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3",
        f"ghcr.io/proofmesh-org/proofmesh-verifier@{verified_digest}",
    ]
    # Read-back mismatch fails.
    assert run_step(promo_script, VERIFIED_DIGEST=verified_digest, DOCKER_ALIAS_DIGEST=previous_digest).returncode != 0


def test_participant_rollback_workflow(tmp_path):
    root = Path(__file__).resolve().parents[1]
    wf_file = root / ".github/workflows/participant-v3-rollback.yml"
    assert wf_file.is_file()
    workflow = yaml.load(wf_file.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    assert list(workflow["on"].keys()) == ["workflow_dispatch"]
    inputs = workflow["on"]["workflow_dispatch"]["inputs"]
    assert inputs["target_tag"]["required"] == "true"
    assert inputs["expected_digest"]["required"] == "true"
    assert workflow["concurrency"] == {
        "group": "participant-v3-stable-alias",
        "cancel-in-progress": "false",
    }
    assert workflow["permissions"] == {"contents": "read"}
    job = workflow["jobs"]["rollback"]
    for clause in (
        "github.repository == 'ProofMesh-org/ProofMesh'",
        "github.ref == 'refs/heads/main'",
        "github.event.repository.default_branch == 'main'",
    ):
        assert clause in job["if"]
    assert job["permissions"] == {"contents": "read", "packages": "write"}

    steps = job["steps"]
    verify_i = next(i for i, s in enumerate(steps) if "Verify rollback target" in s.get("name", ""))
    record_i = next(i for i, s in enumerate(steps) if "Record pre-rollback" in s.get("name", ""))
    upload_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("actions/upload-artifact"))
    login_i = next(i for i, s in enumerate(steps) if s.get("uses", "").startswith("docker/login-action"))
    roll_i = next(i for i, s in enumerate(steps) if "Roll back stable alias" in s.get("name", ""))
    assert verify_i < record_i < upload_i < login_i < roll_i
    assert steps[upload_i]["with"]["name"] == "participant-v3-rollback-audit"
    assert steps[upload_i]["with"]["path"] == "participant-v3-rollback-audit.json"
    assert steps[upload_i]["with"]["if-no-files-found"] == "error"

    if sys.platform == "win32":
        return

    bin_dir = tmp_path / "bin"
    calls_log = tmp_path / "docker-calls.jsonl"
    _make_docker_stub(bin_dir, calls_log)
    target_tag = "participant-v3.3.1"
    expected_digest = "sha256:" + "ef" * 32
    current_digest = "sha256:" + "01" * 32
    gh_sum = tmp_path / "gh_summary"
    rollback_sha = "34" * 20
    rollback_actor = "maintainer-bot"
    rollback_run_id = "987654321"
    base_env = dict(
        PATH=f"{bin_dir}:{os.environ['PATH']}",
        HOME=str(tmp_path),
        RUNNER_TEMP=str(tmp_path),
        GITHUB_REF="refs/heads/main",
        GITHUB_SHA=rollback_sha,
        GITHUB_ACTOR=rollback_actor,
        GITHUB_RUN_ID=rollback_run_id,
        GITHUB_STEP_SUMMARY=str(gh_sum),
        DOCKER_CALLS_LOG=str(calls_log),
        DOCKER_SOURCE_DIGEST=expected_digest,
        DOCKER_ALIAS_DIGEST=current_digest,
    )

    def run_step(script, **extra):
        return subprocess.run(["bash", "-c", script], cwd=tmp_path, env=dict(base_env, **extra), capture_output=True, text=True)

    verify_s, record_s, roll_s = steps[verify_i]["run"], steps[record_i]["run"], steps[roll_i]["run"]
    assert run_step(verify_s, TARGET_TAG=target_tag, EXPECTED_DIGEST=expected_digest).returncode == 0
    assert run_step(verify_s, TARGET_TAG="participant-v3-dev-" + "a" * 40, EXPECTED_DIGEST=expected_digest).returncode != 0
    assert run_step(verify_s, TARGET_TAG=target_tag, EXPECTED_DIGEST="sha256:bad").returncode != 0
    assert run_step(verify_s, TARGET_TAG=target_tag, EXPECTED_DIGEST=current_digest).returncode != 0
    assert run_step(verify_s, TARGET_TAG=target_tag, EXPECTED_DIGEST=expected_digest, GITHUB_REF="refs/heads/dev").returncode != 0
    assert run_step(verify_s, TARGET_TAG=target_tag, EXPECTED_DIGEST=expected_digest, DOCKER_RAW_ARCHS='["arm64"]').returncode != 0

    for mode, expected_prev, should_pass in [
        ("present", current_digest, True),
        ("missing", "none", True),
        ("missing_not_found", "none", True),
        ("host_not_found", None, False),
        ("error", None, False),
    ]:
        gh_sum.write_text("", encoding="utf-8")
        res = run_step(
            record_s,
            TARGET_TAG=target_tag,
            EXPECTED_DIGEST=expected_digest,
            DOCKER_ALIAS_MODE=mode,
        )
        assert (res.returncode == 0) == should_pass, (mode, res.stdout, res.stderr)
        if should_pass:
            summary = gh_sum.read_text(encoding="utf-8")
            assert f"`{expected_prev}`" in summary
            assert f"`{rollback_sha}`" in summary
            assert f"`{rollback_actor}`" in summary
            assert f"`{rollback_run_id}`" in summary
            audit = json.loads((tmp_path / "participant-v3-rollback-audit.json").read_text(encoding="utf-8"))
            assert audit == {
                "alias": "ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3",
                "previous_digest": expected_prev,
                "target_tag": target_tag,
                "expected_digest": expected_digest,
                "github_sha": rollback_sha,
                "actor": rollback_actor,
                "run_id": rollback_run_id,
            }

    calls_log.write_text("", encoding="utf-8")
    assert run_step(roll_s, EXPECTED_DIGEST=expected_digest, DOCKER_ALIAS_DIGEST=expected_digest).returncode == 0
    calls = [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines()]
    create_call = next(c for c in calls if c[:3] == ["buildx", "imagetools", "create"])
    assert create_call[-1] == f"ghcr.io/proofmesh-org/proofmesh-verifier@{expected_digest}"
    assert run_step(roll_s, EXPECTED_DIGEST=expected_digest, DOCKER_ALIAS_DIGEST=current_digest).returncode != 0


@pytest.mark.skipif(sys.platform == "win32", reason="GitHub Actions Linux shell and jq")
def test_participant_publish_reuses_same_lineage_main_image_and_blocks_drift(tmp_path):
    root = Path(__file__).resolve().parents[1]
    workflow = yaml.load((root / ".github/workflows/participant-v3.yml").read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    pub_step = next(s for s in workflow["jobs"]["publish"]["steps"] if s.get("id") == "publish")
    pub_script = pub_step["run"]

    repo = tmp_path / "repo"
    bin_dir = tmp_path / "bin"
    calls_log = tmp_path / "docker-calls.jsonl"
    _make_docker_stub(bin_dir, calls_log)

    stable_tag = (root / "deploy/verifier/release-tag").read_text(encoding="utf-8").strip()
    stable_image = f"ghcr.io/proofmesh-org/proofmesh-verifier:{stable_tag}"
    verified_digest = "sha256:" + "56" * 32

    # Build a real git repository with the 4 verifier image input files + unrelated doc.
    (repo / "deploy/verifier").mkdir(parents=True)
    (repo / "deploy/production").mkdir(parents=True)
    (repo / "tests/cross_repo").mkdir(parents=True)
    (repo / "docs").mkdir(parents=True)
    (repo / "worker/amd64").mkdir(parents=True)
    (repo / "worker/arm64").mkdir(parents=True)
    (repo / "worker/amd64/pm-worker").write_text("amd64", encoding="utf-8")
    (repo / "worker/arm64/pm-worker").write_text("arm64", encoding="utf-8")
    (repo / "deploy/verifier/Dockerfile").write_text("FROM scratch\n", encoding="utf-8")
    (repo / "deploy/verifier/participant-entrypoint.sh").write_text("#!/bin/sh\nexec true\n", encoding="utf-8")
    (repo / "deploy/verifier/release-tag").write_text(f"{stable_tag}\n", encoding="utf-8")
    (repo / "deploy/production/release.json").write_text(
        json.dumps({"goldbach_baseline": {"commit": "c" * 40}}) + "\n",
        encoding="utf-8",
    )
    (repo / "tests/cross_repo/workbenches-v1.json").write_text('{"verifier":{"commit":"' + "a" * 40 + '"}}\n', encoding="utf-8")
    (repo / "docs/README.md").write_text("initial\n", encoding="utf-8")

    gh_out = tmp_path / "gh_output"
    base_env = dict(
        PATH=f"{bin_dir}:{os.environ['PATH']}",
        HOME=str(tmp_path),
        RUNNER_TEMP=str(tmp_path),
        GITHUB_OUTPUT=str(gh_out),
        DOCKER_CALLS_LOG=str(calls_log),
        DOCKER_SOURCE_DIGEST=verified_digest,
        IMAGE=stable_image,
    )

    def git(*args):
        return subprocess.check_output(["git", *args], cwd=repo, env=base_env, text=True).strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.invalid")
    git("add", "deploy", "tests", "docs")
    git("commit", "-qm", "base release")
    ancestor_sha = git("rev-parse", "HEAD")

    # Unrelated doc commit descended from ancestor_sha: all 4 verifier inputs unchanged.
    (repo / "docs/README.md").write_text("doc update\n", encoding="utf-8")
    git("add", "docs/README.md")
    git("commit", "-qm", "unrelated docs")
    doc_sha = git("rev-parse", "HEAD")

    # One commit per critical input file (without bumping release-tag except for the release-tag case).
    drift_commits = {}
    for rel, content in [
        ("deploy/verifier/Dockerfile", "FROM scratch\nLABEL drifted=1\n"),
        ("deploy/verifier/participant-entrypoint.sh", "#!/bin/sh\nexec false\n"),
        ("deploy/verifier/release-tag", "participant-v3.99.0\n"),
        ("tests/cross_repo/workbenches-v1.json", '{"verifier":{"commit":"' + "b" * 40 + '"}}\n'),
    ]:
        git("checkout", "-q", doc_sha)
        (repo / rel).write_text(content, encoding="utf-8")
        git("add", rel)
        git("commit", "-qm", f"drift {rel}")
        drift_commits[rel] = git("rev-parse", "HEAD")

    # Unrelated side branch commit (not an ancestor of doc_sha).
    git("checkout", "-q", "--orphan", "unrelated")
    git("commit", "--allow-empty", "-qm", "unrelated history")
    unrelated_sha = git("rev-parse", "HEAD")
    git("checkout", "-q", "main")

    def run_publish(**extra):
        gh_out.write_text("", encoding="utf-8")
        calls_log.write_text("", encoding="utf-8")
        pushed_marker = calls_log.with_suffix(".pushed")
        if pushed_marker.exists():
            pushed_marker.unlink()
        env = dict(base_env, **extra)
        res = subprocess.run(["bash", "-c", pub_script], cwd=repo, env=env, capture_output=True, text=True)
        calls = [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines() if line.strip()]
        built = any(c[:2] == ["buildx", "build"] for c in calls)
        return res, calls, built, gh_out.read_text(encoding="utf-8")

    # 1. main + workflow_dispatch with existing immutable tag from ancestor_sha and zero critical diff -> reuse!
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_SHA=doc_sha,
        DOCKER_IMAGE_REV=ancestor_sha,
    )
    assert res.returncode == 0, res.stderr + res.stdout
    assert not built
    assert f"digest={verified_digest}" in out

    # 2. main + workflow_dispatch with existing tag from exact HEAD -> reuse!
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_SHA=doc_sha,
        DOCKER_IMAGE_REV=doc_sha,
    )
    assert res.returncode == 0, res.stderr + res.stdout
    assert not built
    assert f"digest={verified_digest}" in out

    # 3. main + push encountering existing immutable tag -> refused!
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="push",
        GITHUB_SHA=doc_sha,
        DOCKER_IMAGE_REV=ancestor_sha,
    )
    assert res.returncode != 0
    assert not built
    assert "Release tag already exists" in res.stdout + res.stderr
    assert out == ""

    # 4. Mismatched, missing, null, or malformed revision labels -> fail closed!
    for label_env in [
        dict(DOCKER_IMAGE_AMD64_REV=ancestor_sha, DOCKER_IMAGE_ARM64_REV=doc_sha),
        dict(DOCKER_IMAGE_AMD64_REV=ancestor_sha, DOCKER_IMAGE_ARM64_REV="__MISSING__"),
        dict(DOCKER_IMAGE_AMD64_REV=ancestor_sha, DOCKER_IMAGE_ARM64_REV="__NO_LABEL__"),
        dict(DOCKER_IMAGE_AMD64_REV="__NULL__", DOCKER_IMAGE_ARM64_REV="__NULL__"),
        dict(DOCKER_IMAGE_REV="not-a-sha"),
    ]:
        res, _calls, built, out = run_publish(
            GITHUB_REF="refs/heads/main",
            GITHUB_EVENT_NAME="workflow_dispatch",
            GITHUB_SHA=doc_sha,
            **label_env,
        )
        assert res.returncode != 0, label_env
        assert not built
        assert out == ""

    # 5. Single-arch existing tag -> fail closed!
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_SHA=doc_sha,
        DOCKER_IMAGE_REV=ancestor_sha,
        DOCKER_RAW_ARCHS='["amd64"]',
    )
    assert res.returncode != 0
    assert not built
    assert out == ""

    # 6. Revision not an ancestor of GITHUB_SHA (unrelated or unknown commit) -> fail closed!
    for bad_rev in (unrelated_sha, "deadbeef" * 5):
        res, _calls, built, out = run_publish(
            GITHUB_REF="refs/heads/main",
            GITHUB_EVENT_NAME="workflow_dispatch",
            GITHUB_SHA=doc_sha,
            DOCKER_IMAGE_REV=bad_rev,
        )
        assert res.returncode != 0, bad_rev
        assert not built
        assert out == ""

    # 7. Any diff in any of the 4 critical verifier inputs -> fail closed!
    for rel, drift_sha in drift_commits.items():
        res, _calls, built, out = run_publish(
            GITHUB_REF="refs/heads/main",
            GITHUB_EVENT_NAME="workflow_dispatch",
            GITHUB_SHA=drift_sha,
            DOCKER_IMAGE_REV=ancestor_sha,
        )
        assert res.returncode != 0, rel
        assert not built
        assert out == ""

    # 8. Unknown lookup error -> fail closed AND print raw lookup error to stderr (E3)!
    raw_err = "lookup ghcr.io: temporary DNS failure\nERROR: 500 Internal Server Error\n"
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_SHA=doc_sha,
        DOCKER_SOURCE_RC="1",
        DOCKER_SOURCE_ERR=raw_err,
    )
    assert res.returncode != 0
    assert not built
    assert out == ""
    assert "temporary DNS failure" in res.stderr
    assert "500 Internal Server Error" in res.stderr

    # 9. DEV retry still reuses existing DEV tag without rebuilding.
    dev_sha = "cd" * 20
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/dev",
        GITHUB_EVENT_NAME="push",
        GITHUB_SHA=dev_sha,
        IMAGE=f"ghcr.io/proofmesh-org/proofmesh-verifier:participant-v3-dev-{dev_sha}",
    )
    assert res.returncode == 0, res.stderr + res.stdout
    assert not built
    assert f"digest={verified_digest}" in out

    # 10. Missing tag (manifest unknown) builds & pushes once and outputs digest.
    res, _calls, built, out = run_publish(
        GITHUB_REF="refs/heads/main",
        GITHUB_EVENT_NAME="workflow_dispatch",
        GITHUB_SHA=doc_sha,
        DOCKER_SOURCE_RC="1",
        DOCKER_SOURCE_ERR="ERROR: manifest unknown: manifest unknown\n",
    )
    assert res.returncode == 0, res.stderr + res.stdout
    assert built
    assert f"digest={verified_digest}" in out


def test_workflows_never_hardcode_raw_verifier_sha():
    root = Path(__file__).resolve().parents[1]
    for wf_path in sorted((root / ".github/workflows").glob("*.yml")):
        text = wf_path.read_text(encoding="utf-8")
        assert not re.search(
            r"repository:\s*ProofMesh-org/ProofMesh-Verifier\b[\s\S]{0,300}?\bref:\s*[0-9a-f]{40}\b",
            text,
        ), f"{wf_path.name} hardcodes a raw ProofMesh-Verifier SHA"
    bom_wf = (root / ".github/workflows/bom-drift.yml").read_text(encoding="utf-8")
    assert "python3 deploy/production/plan.py --check-bom" in bom_wf
    assert "cmp deploy/verifier/compose.yml" in bom_wf


@pytest.mark.skipif(sys.platform != "linux", reason="Linux participant image")
def test_participant_entrypoint_requires_valid_revision_and_exports_workspace_lock(tmp_path):
    root = Path(__file__).resolve().parents[1]
    script = (root / "deploy/verifier/participant-entrypoint.sh").read_text(encoding="utf-8")
    rev_file = tmp_path / ".proofmesh-revision"
    probe = (
        script.replace("/opt/proofmesh/pm-worker", '"$TEST_WORKER"')
        .replace("/project/.proofmesh-revision", str(rev_file))
    )
    base_env = {
        k: v
        for k, v in os.environ.items()
        if k
        not in {
            "PM_VERIFY_PLANS",
            "PM_VERIFY_PROJECT_REVISION",
            "PROOFMESH_PROJECT_REVISION",
            "PROOFMESH_IMAGE_REVISION",
            "PM_VERIFY_WORKSPACE_LOCK",
        }
    }
    base_env.update(
        TEST_WORKER=sys.executable,
        PM_VERIFY_LEAN_TOOLCHAIN="leanprover/lean4:v4.36.0",
        PM_VERIFY_LAKE_MANIFEST_SHA256="a" * 64,
    )

    # Missing revision file fails closed with exit code 2 (never hashes lake-manifest.json).
    missing = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c", "print('ok')"],
        env=base_env,
        capture_output=True,
        text=True,
    )
    assert missing.returncode == 2
    assert "missing or invalid 40-hex" in missing.stderr

    # Malformed and multiline revision files or env vars fail closed with exit code 2.
    valid_rev = "1598e3408e397d4d6598fda18ad796b9ff5eec5b"
    for bad_text in (
        "not-a-sha\n",
        f"{valid_rev}\nevil\n",
        f"{valid_rev[:20]}\n{valid_rev[20:]}",
        f"{valid_rev}\n\n",
    ):
        rev_file.write_text(bad_text, encoding="utf-8")
        bad = subprocess.run(
            ["/bin/sh", "-c", probe, "entrypoint", "-c", "print('ok')"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        assert bad.returncode == 2, repr(bad_text)

    bad_env = dict(base_env, PROOFMESH_PROJECT_REVISION=f"{valid_rev}\nevil")
    bad_env_res = subprocess.run(
        ["/bin/sh", "-c", probe, "entrypoint", "-c", "print('ok')"],
        env=bad_env,
        capture_output=True,
        text=True,
    )
    assert bad_env_res.returncode == 2

    # Valid 40-hex revision file succeeds and exports PM_VERIFY_WORKSPACE_LOCK.
    rev_file.write_text(valid_rev + "\n", encoding="utf-8")
    ok = subprocess.run(
        [
            "/bin/sh",
            "-c",
            probe,
            "entrypoint",
            "-c",
            "import json, os; print(json.dumps({"
            "'rev': os.environ.get('PM_VERIFY_PROJECT_REVISION'), "
            "'lock': os.environ.get('PM_VERIFY_WORKSPACE_LOCK')}))",
        ],
        env=base_env,
        check=True,
        capture_output=True,
        text=True,
    )
    assert json.loads(ok.stdout.strip()) == {
        "rev": valid_rev,
        "lock": "/tmp/proofmesh-workspace.lock",
    }

@pytest.mark.parametrize("checkout_crlf", [False, True])
def test_dev_compose_checks_embedded_candidate(tmp_path, checkout_crlf):
    from zipfile import ZipFile
    from scripts.check_dev_compose import check_dev_compose

    root = Path(__file__).resolve().parents[1]
    stable = (root / "deploy/verifier/compose.yml").read_bytes().replace(b"\r\n", b"\n")
    compose = tmp_path / "compose.yml"
    compose.write_bytes(stable.replace(b"\n", b"\r\n") if checkout_crlf else stable)
    revision = "a" * 40
    candidate = re.sub(
        rb"participant-v3\.\d+\.\d+",
        b"participant-v3-dev-" + revision.encode(),
        stable,
    )
    bundle = tmp_path / "client.pyz"
    cases = (
        (candidate, True),
        (stable, False),
        (candidate + b"\n", False),
        (candidate.replace(b"\n", b"\r\n"), False),
        (candidate.replace(b"    init:", b"   init:", 1), False),
    )
    for contents, valid in cases:
        with ZipFile(bundle, "w") as archive:
            archive.writestr("proofmesh_client/installers/compose.yml", contents)
        if valid:
            check_dev_compose(compose, bundle, revision)
        else:
            with pytest.raises(ValueError, match="Compose differs"):
                check_dev_compose(compose, bundle, revision)
